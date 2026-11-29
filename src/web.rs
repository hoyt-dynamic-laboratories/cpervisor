//! Managed, bounded web retrieval and ordered web-search provider fallback.
use crate::clock::timestamp;
use crate::logging::{write_json_record, SharedLog};
use crate::process_runner::{run_process, ProcessOutput, ProcessSpec, StdoutSpec};
use crate::provider::CancellationToken;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::web_limits::{
    WEB_CONNECT_TIMEOUT_SECONDS, WEB_MAX_BODY_BYTES, WEB_MAX_REDIRECTS, WEB_MAX_RETURN_BYTES,
    WEB_OPERATION_TIMEOUT_SECONDS,
};
pub(crate) const WEB_FAILURE_COOLDOWN_SECONDS: u64 = 30;
pub(crate) const WEB_COURTESY_COOLDOWN_SECONDS: u64 = 5;
const WEB_STDERR_MAX_BYTES: usize = 128 * 1024;
const SEARCH_PARSER_MAX_BYTES: usize = 256 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn automated_user_agent() -> String {
    format!("cpervisor/{}", env!("CARGO_PKG_VERSION"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchProvider {
    Brave,
    Bing,
    Google,
}

impl SearchProvider {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "brave" => Some(Self::Brave),
            "bing" => Some(Self::Bing),
            "google" => Some(Self::Google),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Brave => "brave",
            Self::Bing => "bing",
            Self::Google => "google",
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Brave => "https://search.brave.com/search",
            Self::Bing => "https://www.bing.com/search",
            Self::Google => "https://www.google.com/search",
        }
    }

    fn hostname(self) -> &'static str {
        match self {
            Self::Brave => "search.brave.com",
            Self::Bing => "www.bing.com",
            Self::Google => "www.google.com",
        }
    }

    fn owns_hostname(self, host: &str) -> bool {
        match self {
            Self::Brave => host == "brave.com" || host.ends_with(".brave.com"),
            Self::Bing => host == "bing.com" || host.ends_with(".bing.com"),
            Self::Google => host == "google.com" || host.ends_with(".google.com"),
        }
    }

    fn request_url(self, query: &str) -> String {
        match self {
            Self::Brave => format!("{}?q={}&source=web", self.endpoint(), percent_encode(query)),
            Self::Bing | Self::Google => {
                format!("{}?q={}", self.endpoint(), percent_encode(query))
            }
        }
    }

    fn http_action(self, status: u16) -> ProviderHttpAction {
        match self {
            Self::Brave | Self::Bing | Self::Google => match status {
                200..=299 => ProviderHttpAction::Parse,
                403 => ProviderHttpAction::Refused,
                429 => ProviderHttpAction::RateLimited,
                _ => ProviderHttpAction::Failed,
            },
        }
    }

    fn parse_html(
        self,
        runtime: &WebRuntime,
        html: Vec<u8>,
        remaining: Duration,
        cancel: &CancellationToken,
    ) -> Result<Value, WebExecution> {
        run_search_parser(runtime, self, html, remaining, cancel)
    }

    fn destination(self, href: &str) -> Option<String> {
        let absolute = if href.starts_with("//") {
            format!("https:{href}")
        } else if href.starts_with('/') {
            match self {
                Self::Brave => format!("https://search.brave.com{href}"),
                Self::Bing => format!("https://www.bing.com{href}"),
                Self::Google => format!("https://www.google.com{href}"),
            }
        } else {
            href.to_string()
        };
        let parsed = ParsedUrl::parse(&absolute).ok()?;

        if self == Self::Google && self.owns_hostname(&parsed.host) && parsed.path == "/url" {
            if let Some(query) = parsed.query.as_deref() {
                for pair in query.split('&') {
                    if let Some((key, value)) = pair.split_once('=') {
                        if matches!(key, "q" | "url") {
                            let decoded = percent_decode(value)?;
                            return ParsedUrl::parse(&decoded).ok().map(|url| url.network_url);
                        }
                    }
                }
            }
        }

        (!self.owns_hostname(&parsed.host)).then_some(parsed.network_url)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderHttpAction {
    Parse,
    Refused,
    RateLimited,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    Curl,
    Wget,
}

impl Backend {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Curl => "curl",
            Self::Wget => "wget",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WebExecution {
    pub(crate) content: String,
    pub(crate) is_error: bool,
    pub(crate) code: &'static str,
}

impl WebExecution {
    fn success(value: Value) -> Self {
        Self {
            content: value.to_string(),
            is_error: false,
            code: "OK",
        }
    }

    fn error(code: &'static str, value: Value) -> Self {
        Self {
            content: value.to_string(),
            is_error: true,
            code,
        }
    }

    pub(crate) fn simple_error(code: &'static str, message: impl std::fmt::Display) -> Self {
        Self::error(
            code,
            json!({"ok": false, "error": {"code": code, "message": message.to_string()}}),
        )
    }
}

trait MonotonicClock: Send + Sync {
    fn now(&self) -> Duration;
}

struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl MonotonicClock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct FailureKey {
    tool: String,
    request: String,
}

#[derive(Clone, Debug, Default)]
struct FailureBudget {
    failures: u8,
    locked: bool,
}

#[derive(Clone, Debug)]
struct HostCooldown {
    until: Duration,
    reason: &'static str,
}

#[derive(Default)]
struct InterlockState {
    failures: HashMap<FailureKey, FailureBudget>,
    cooldowns: HashMap<String, HostCooldown>,
    busy: bool,
}

pub(crate) struct WebRuntime {
    enabled: bool,
    cwd: PathBuf,
    log: SharedLog,
    clock: Arc<dyn MonotonicClock>,
    state: Mutex<InterlockState>,
}

impl WebRuntime {
    pub(crate) fn new(enabled: bool, cwd: PathBuf, log: SharedLog) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            cwd,
            log,
            clock: Arc::new(SystemClock::new()),
            state: Mutex::new(InterlockState::default()),
        })
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    fn failure_snapshot(&self, key: &FailureKey) -> (u8, u8, bool) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|_| crate::logging::log_failure_exit("web interlock mutex poisoned"));
        let budget = state.failures.get(key).cloned().unwrap_or_default();
        (
            budget.failures,
            3_u8.saturating_sub(budget.failures),
            budget.locked,
        )
    }

    fn blocked(
        &self,
        reason: &'static str,
        tool: &str,
        host: &str,
        key: &FailureKey,
        remaining: Option<Duration>,
    ) -> WebExecution {
        let (used, left, _) = self.failure_snapshot(key);
        let remaining_ms = remaining.map(|value| value.as_millis() as u64);
        write_json_record(
            &self.log,
            "WEB",
            json!({
                "kind": "blocked",
                "timestamp": timestamp(),
                "tool": tool,
                "hostname": host,
                "reason": reason,
                "failed_attempts_used": used,
                "attempts_remaining": left,
                "remaining_cooldown_ms": remaining_ms,
            }),
        );
        WebExecution::error(
            "WEB_BLOCKED",
            json!({
                "ok": false,
                "error": {"code": "WEB_BLOCKED", "message": format!("managed web request blocked: {reason}")},
                "reason": reason,
                "tool": tool,
                "hostname": host,
                "failed_attempts_used": used,
                "attempts_remaining": left,
                "remaining_cooldown_ms": remaining_ms,
            }),
        )
    }

    fn begin(
        self: &Arc<Self>,
        tool: &str,
        key: FailureKey,
        host: &str,
        log_target: &str,
    ) -> Result<WebLease, WebExecution> {
        if !self.enabled {
            return Err(WebExecution::error(
                "WEB_DISABLED",
                json!({
                    "ok": false,
                    "error": {"code": "WEB_DISABLED", "message": "managed web access is disabled"},
                    "tool": tool,
                    "target": log_target,
                }),
            ));
        }

        let now = self.clock.now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|_| crate::logging::log_failure_exit("web interlock mutex poisoned"));
        if state.busy {
            drop(state);
            return Err(self.blocked("busy", tool, host, &key, None));
        }
        if let Some(budget) = state.failures.get(&key) {
            if budget.locked {
                drop(state);
                return Err(self.blocked("locked", tool, host, &key, None));
            }
        }
        if let Some(cooldown) = state.cooldowns.get(host) {
            if cooldown.until > now {
                let remaining = cooldown.until - now;
                let reason = cooldown.reason;
                drop(state);
                return Err(self.blocked(reason, tool, host, &key, Some(remaining)));
            }
        }
        state.cooldowns.retain(|_, value| value.until > now);
        state.busy = true;
        drop(state);

        write_json_record(
            &self.log,
            "WEB",
            json!({
                "kind": "attempt_started",
                "timestamp": timestamp(),
                "tool": tool,
                "hostname": host,
                "target": log_target,
            }),
        );
        Ok(WebLease {
            runtime: Arc::clone(self),
            tool: tool.to_string(),
            active: true,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttemptDisposition {
    Success,
    Failure,
    CourtesyLimit,
    Neutral,
}

struct WebLease {
    runtime: Arc<WebRuntime>,
    tool: String,
    active: bool,
}

impl WebLease {
    fn check_redirect(&self, key: &FailureKey, host: &str) -> Result<(), WebExecution> {
        let now = self.runtime.clock.now();
        let state =
            self.runtime.state.lock().unwrap_or_else(|_| {
                crate::logging::log_failure_exit("web interlock mutex poisoned")
            });
        if state.failures.get(key).is_some_and(|budget| budget.locked) {
            drop(state);
            return Err(self.runtime.blocked("locked", &self.tool, host, key, None));
        }
        if let Some(cooldown) = state.cooldowns.get(host) {
            if cooldown.until > now {
                let reason = cooldown.reason;
                let remaining = cooldown.until - now;
                drop(state);
                return Err(self
                    .runtime
                    .blocked(reason, &self.tool, host, key, Some(remaining)));
            }
        }
        Ok(())
    }

    fn finish(
        mut self,
        key: &FailureKey,
        host: &str,
        disposition: AttemptDisposition,
        retry_after: Option<Duration>,
        detail: &str,
    ) {
        let now = self.runtime.clock.now();
        let mut state =
            self.runtime.state.lock().unwrap_or_else(|_| {
                crate::logging::log_failure_exit("web interlock mutex poisoned")
            });
        state.busy = false;
        let mut locked = false;
        match disposition {
            AttemptDisposition::Success => {
                let budget = state.failures.entry(key.clone()).or_default();
                if !budget.locked {
                    budget.failures = 0;
                }
            }
            AttemptDisposition::Failure => {
                let budget = state.failures.entry(key.clone()).or_default();
                if !budget.locked {
                    budget.failures = budget.failures.saturating_add(1).min(3);
                    if budget.failures >= 3 {
                        budget.locked = true;
                    }
                }
                locked = budget.locked;
                let base = Duration::from_secs(WEB_FAILURE_COOLDOWN_SECONDS);
                let duration = retry_after.map_or(base, |value| value.max(base));
                state.cooldowns.insert(
                    host.to_string(),
                    HostCooldown {
                        until: now + duration,
                        reason: "failure_cooldown",
                    },
                );
            }
            AttemptDisposition::CourtesyLimit => {
                let base = Duration::from_secs(WEB_COURTESY_COOLDOWN_SECONDS);
                let duration = retry_after.map_or(base, |value| value.max(base));
                state.cooldowns.insert(
                    host.to_string(),
                    HostCooldown {
                        until: now + duration,
                        reason: "courtesy_cooldown",
                    },
                );
            }
            AttemptDisposition::Neutral => {}
        }
        let budget = state.failures.get(key).cloned().unwrap_or_default();
        drop(state);
        self.active = false;

        write_json_record(
            &self.runtime.log,
            "WEB",
            json!({
                "kind": "attempt_result",
                "timestamp": timestamp(),
                "tool": self.tool.as_str(),
                "hostname": host,
                "disposition": format!("{disposition:?}"),
                "detail": detail,
                "failed_attempts_used": budget.failures,
                "attempts_remaining": 3_u8.saturating_sub(budget.failures),
                "locked": budget.locked || locked,
            }),
        );
    }
}

impl Drop for WebLease {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut state) = self.runtime.state.lock() {
            state.busy = false;
        }
    }
}

#[derive(Clone, Debug)]
struct ParsedUrl {
    network_url: String,
    scheme: String,
    host: String,
    host_display: String,
    port: u16,
    path: String,
    query: Option<String>,
    normalized: String,
}

impl ParsedUrl {
    fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("URL must be non-empty".to_string());
        }
        if raw
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_ascii_control())
        {
            return Err(
                "URL must not contain unescaped whitespace or control characters".to_string(),
            );
        }
        let without_fragment = raw.split_once('#').map_or(raw, |(left, _)| left);
        let (scheme_raw, rest) = without_fragment
            .split_once("://")
            .ok_or_else(|| "URL must use http:// or https://".to_string())?;
        let scheme = scheme_raw.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            _ => return Err("only HTTP and HTTPS URLs are supported".to_string()),
        };
        let authority_end = rest.find(|ch| ch == '/' || ch == '?').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() {
            return Err("URL is missing a hostname".to_string());
        }
        let host_port = authority
            .rsplit_once('@')
            .map_or(authority, |(_, right)| right);
        let (host, host_display, port) = if host_port.starts_with('[') {
            let close = host_port
                .find(']')
                .ok_or_else(|| "malformed IPv6 hostname".to_string())?;
            let host = host_port[1..close].to_ascii_lowercase();
            if host.is_empty() {
                return Err("URL is missing a hostname".to_string());
            }
            let suffix = &host_port[close + 1..];
            let port = if suffix.is_empty() {
                default_port
            } else if let Some(value) = suffix.strip_prefix(':') {
                parse_port(value)?
            } else {
                return Err("malformed hostname/port".to_string());
            };
            (host.clone(), format!("[{host}]"), port)
        } else {
            let mut host = host_port;
            let mut port = default_port;
            if let Some((left, right)) = host_port.rsplit_once(':') {
                if right.is_empty() || !right.chars().all(|ch| ch.is_ascii_digit()) {
                    return Err("malformed hostname/port".to_string());
                }
                host = left;
                port = parse_port(right)?;
            }
            if host.is_empty() || host.contains(':') {
                return Err(
                    "URL is missing a hostname or contains malformed IPv6 syntax".to_string(),
                );
            }
            let host = host.to_ascii_lowercase();
            (host.clone(), host, port)
        };

        let tail = &rest[authority_end..];
        let (path, query) = if tail.is_empty() {
            ("/".to_string(), None)
        } else if let Some(query) = tail.strip_prefix('?') {
            ("/".to_string(), Some(query.to_string()))
        } else if let Some((path, query)) = tail.split_once('?') {
            (normalize_path(path), Some(query.to_string()))
        } else {
            (normalize_path(tail), None)
        };
        let normalized = format!(
            "{}://{}:{}{}{}",
            scheme,
            host_display,
            port,
            path,
            query
                .as_ref()
                .map(|value| format!("?{value}"))
                .unwrap_or_default()
        );
        Ok(Self {
            network_url: without_fragment.to_string(),
            scheme,
            host,
            host_display,
            port,
            path,
            query,
            normalized,
        })
    }

    fn origin(&self) -> String {
        let default = (self.scheme == "http" && self.port == 80)
            || (self.scheme == "https" && self.port == 443);
        if default {
            format!("{}://{}", self.scheme, self.host_display)
        } else {
            format!("{}://{}:{}", self.scheme, self.host_display, self.port)
        }
    }

    fn resolve(&self, location: &str) -> Result<Self, String> {
        let location = location.trim();
        if location.is_empty() {
            return Err("redirect response has an empty Location header".to_string());
        }
        if location.contains("://") {
            return Self::parse(location);
        }
        if location.starts_with("//") {
            return Self::parse(&format!("{}:{location}", self.scheme));
        }
        if location.starts_with('/') {
            return Self::parse(&format!("{}{}", self.origin(), location));
        }
        if location.starts_with('?') {
            return Self::parse(&format!("{}{}{}", self.origin(), self.path, location));
        }
        if location.starts_with('#') {
            let query = self
                .query
                .as_ref()
                .map(|value| format!("?{value}"))
                .unwrap_or_default();
            return Self::parse(&format!("{}{}{}", self.origin(), self.path, query));
        }
        let base = self
            .path
            .rsplit_once('/')
            .map(|(left, _)| format!("{left}/"))
            .unwrap_or_else(|| "/".to_string());
        Self::parse(&format!("{}{}{}", self.origin(), base, location))
    }
}

fn parse_port(raw: &str) -> Result<u16, String> {
    raw.parse::<u16>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "URL port must be an integer from 1 through 65535".to_string())
}

fn normalize_path(raw: &str) -> String {
    if raw.is_empty() {
        "/".to_string()
    } else {
        raw.to_string()
    }
}

fn failure_key(tool: &str, parsed: &ParsedUrl) -> FailureKey {
    FailureKey {
        tool: tool.to_string(),
        request: parsed.normalized.clone(),
    }
}

fn executable_available(name: &str) -> bool {
    let is_executable_file = |path: &Path| {
        fs::metadata(path).is_ok_and(|metadata| {
            metadata.is_file() && (metadata.permissions().mode() & 0o111 != 0)
        })
    };
    if name.contains('/') {
        return is_executable_file(Path::new(name));
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| is_executable_file(&dir.join(name)))
}

fn select_transport_with<F>(preferred: Option<Backend>, exists: F) -> Result<Backend, WebExecution>
where
    F: Fn(&str) -> bool,
{
    match preferred {
        Some(Backend::Curl) => {
            if exists("curl") {
                Ok(Backend::Curl)
            } else {
                Err(WebExecution::simple_error(
                    "DEPENDENCY_MISSING",
                    "required executable is missing: curl",
                ))
            }
        }
        Some(Backend::Wget) => {
            if exists("wget") {
                Ok(Backend::Wget)
            } else {
                Err(WebExecution::simple_error(
                    "DEPENDENCY_MISSING",
                    "required executable is missing: wget",
                ))
            }
        }
        None => {
            if exists("curl") {
                Ok(Backend::Curl)
            } else if exists("wget") {
                Ok(Backend::Wget)
            } else {
                Err(WebExecution::simple_error(
                    "DEPENDENCY_MISSING",
                    "no supported web transport is installed; expected curl or wget",
                ))
            }
        }
    }
}

pub(crate) fn select_transport(preferred: Option<Backend>) -> Result<Backend, WebExecution> {
    select_transport_with(preferred, executable_available)
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hi = hex(bytes[index + 1])?;
                let lo = hex(bytes[index + 2])?;
                out.push((hi << 4) | lo);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn redact_url_for_log(parsed: &ParsedUrl) -> String {
    let query = parsed.query.as_ref().map(|raw| {
        raw.split('&')
            .map(|part| {
                part.split_once('=')
                    .map(|(key, _)| format!("{key}=<redacted>"))
                    .unwrap_or_else(|| part.to_string())
            })
            .collect::<Vec<_>>()
            .join("&")
    });
    format!(
        "{}{}{}",
        parsed.origin(),
        parsed.path,
        query.map(|value| format!("?{value}")).unwrap_or_default()
    )
}

#[derive(Default, Debug)]
struct HeaderBlock {
    status: Option<u16>,
    headers: HashMap<String, String>,
}

fn parse_headers(bytes: &[u8]) -> HeaderBlock {
    let text = String::from_utf8_lossy(bytes);
    let mut current = HeaderBlock::default();
    let mut last = HeaderBlock::default();
    let mut in_block = false;
    for raw in text.lines() {
        let line = raw.trim_matches(|ch| ch == '\r' || ch == ' ' || ch == '\t');
        if line.starts_with("HTTP/") {
            if in_block && current.status.is_some() {
                last = current;
                current = HeaderBlock::default();
            }
            current.status = line
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse::<u16>().ok());
            in_block = true;
            continue;
        }
        if in_block {
            if line.is_empty() {
                if current.status.is_some() {
                    last = current;
                    current = HeaderBlock::default();
                }
                in_block = false;
            } else if let Some((name, value)) = line.split_once(':') {
                current
                    .headers
                    .insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
    }
    if current.status.is_some() {
        current
    } else {
        last
    }
}

fn temp_header_path(cwd: &Path) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = cwd.join(format!(
            ".cpervisor-web-{}-{serial}.headers",
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("cannot create managed-web header file: {error}")),
        }
    }
    Err("cannot allocate a unique managed-web header file".to_string())
}

fn process_failure_text(output: &ProcessOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr.bytes)
        .trim()
        .to_string();
    if !stderr.is_empty() {
        stderr
    } else if output.timed_out {
        "managed operation timed out".to_string()
    } else {
        format!(
            "transport exited with code {:?} signal {:?}",
            output.exit_code, output.signal
        )
    }
}

fn looks_incompatible(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown option")
        || lower.contains("unrecognized option")
        || lower.contains("illegal option")
        || lower.contains("invalid option")
}

struct SingleResponse {
    output: ProcessOutput,
    header: HeaderBlock,
    body: Vec<u8>,
}

fn run_transport_once(
    runtime: &WebRuntime,
    backend: Backend,
    url: &ParsedUrl,
    body_budget: usize,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<SingleResponse, WebExecution> {
    if timeout.is_zero() {
        return Err(WebExecution::simple_error(
            "WEB_TIMEOUT",
            "managed operation deadline expired before request start",
        ));
    }
    let args: Vec<OsString>;
    let header_path = if backend == Backend::Curl {
        match temp_header_path(&runtime.cwd) {
            Ok(path) => Some(path),
            Err(error) => return Err(WebExecution::simple_error("WEB_LOCAL_FAILED", error)),
        }
    } else {
        None
    };
    let timeout_secs = timeout.as_secs().max(1).min(WEB_OPERATION_TIMEOUT_SECONDS);
    match backend {
        Backend::Curl => {
            let header = header_path.as_ref().expect("curl header path missing");
            args = vec![
                "-q".into(),
                "--globoff".into(),
                "--silent".into(),
                "--show-error".into(),
                "--user-agent".into(),
                automated_user_agent().into(),
                "--retry".into(),
                "0".into(),
                "--connect-timeout".into(),
                WEB_CONNECT_TIMEOUT_SECONDS.to_string().into(),
                "--max-time".into(),
                timeout_secs.to_string().into(),
                "--max-redirs".into(),
                "0".into(),
                "--proto".into(),
                "=http,https".into(),
                "--proto-redir".into(),
                "=http,https".into(),
                "--dump-header".into(),
                header.as_os_str().to_owned(),
                "--output".into(),
                "-".into(),
                "--url".into(),
                url.network_url.clone().into(),
            ];
        }
        Backend::Wget => {
            args = vec![
                "--no-config".into(),
                "--server-response".into(),
                format!("--user-agent={}", automated_user_agent()).into(),
                "--tries=1".into(),
                format!("--dns-timeout={WEB_CONNECT_TIMEOUT_SECONDS}").into(),
                format!("--connect-timeout={WEB_CONNECT_TIMEOUT_SECONDS}").into(),
                format!("--read-timeout={timeout_secs}").into(),
                "--max-redirect=0".into(),
                "--output-document=-".into(),
                "--".into(),
                url.network_url.clone().into(),
            ];
        }
    }
    let result = run_process(
        ProcessSpec {
            executable: backend.name().into(),
            args,
            cwd: runtime.cwd.clone(),
            stdin_bytes: None,
            stdout: StdoutSpec::Capture {
                limit: body_budget,
                terminate_on_limit: true,
            },
            stderr_limit: WEB_STDERR_MAX_BYTES,
            timeout,
        },
        cancel,
    );
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            if let Some(path) = header_path {
                let _ = fs::remove_file(path);
            }
            let code = if error.error.kind() == std::io::ErrorKind::NotFound {
                "DEPENDENCY_MISSING"
            } else {
                "WEB_LOCAL_FAILED"
            };
            return Err(WebExecution::simple_error(
                code,
                format!("cannot start {}: {}", backend.name(), error.error),
            ));
        }
    };
    let header_bytes = if let Some(path) = header_path {
        let bytes = fs::read(&path).unwrap_or_default();
        let _ = fs::remove_file(path);
        bytes
    } else {
        output.stderr.bytes.clone()
    };
    let header = parse_headers(&header_bytes);
    let body = output
        .stdout
        .as_ref()
        .map(|capture| capture.bytes.clone())
        .unwrap_or_default();
    Ok(SingleResponse {
        output,
        header,
        body,
    })
}

fn parse_retry_after(value: Option<&str>) -> Option<Duration> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    parse_imf_fixdate(value).and_then(|target| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
        (target > now).then(|| Duration::from_secs((target - now) as u64))
    })
}

fn parse_imf_fixdate(value: &str) -> Option<i64> {
    // RFC 7231 preferred HTTP-date form: Sun, 06 Nov 1994 08:49:37 GMT
    let mut parts = value.split_whitespace();
    let _weekday = parts.next()?;
    let day = parts.next()?.parse::<i64>().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts.next()?.parse::<i64>().ok()?;
    let time = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut hms = time.split(':');
    let hour = hms.next()?.parse::<i64>().ok()?;
    let minute = hms.next()?.parse::<i64>().ok()?;
    let second = hms.next()?.parse::<i64>().ok()?;
    if hms.next().is_some() || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day)? * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) {
        return None;
    }
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * adjusted_month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn content_type(header: &HeaderBlock) -> Option<String> {
    header.headers.get("content-type").map(|value| {
        value
            .split(';')
            .next()
            .unwrap_or(value)
            .trim()
            .to_ascii_lowercase()
    })
}

fn is_textual(content_type: Option<&str>, body: &[u8]) -> bool {
    match content_type {
        Some(value) => {
            value.starts_with("text/")
                || value == "application/json"
                || value.ends_with("+json")
                || value == "application/xml"
                || value.ends_with("+xml")
        }
        None => !body.contains(&0) && std::str::from_utf8(body).is_ok(),
    }
}

fn is_html(content_type: Option<&str>) -> bool {
    matches!(content_type, Some("text/html" | "application/xhtml+xml"))
}

fn truncate_utf8(bytes: &[u8], max: usize) -> (String, bool) {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= max {
        return (text.into_owned(), false);
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn bounded_text(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

struct Retrieval {
    requested: ParsedUrl,
    final_url: ParsedUrl,
    status: u16,
    content_type: Option<String>,
    body: Vec<u8>,
    backend: Backend,
    elapsed: Duration,
    retry_after: Option<Duration>,
    active_key: FailureKey,
    active_host: String,
    redirect_count: usize,
    network_downloaded_bytes: u64,
    raw_body_bytes: u64,
    download_limit_hit: bool,
    process_exit_code: Option<i32>,
    process_signal: Option<i32>,
}

#[allow(clippy::too_many_arguments)]
fn log_network_attempt_result(
    runtime: &WebRuntime,
    tool: &str,
    requested_url: &str,
    final_url: Option<&str>,
    backend: Backend,
    provider: Option<&str>,
    http_status: Option<u16>,
    content_type: Option<&str>,
    redirect_count: usize,
    elapsed: Duration,
    network_downloaded_bytes: u64,
    raw_body_bytes: u64,
    download_limit_hit: bool,
    outcome: &str,
    failure_stage: Option<&str>,
    failure_reason: Option<&str>,
    timeout_or_limit: Option<&str>,
    process_exit_code: Option<i32>,
    process_signal: Option<i32>,
) {
    write_json_record(
        &runtime.log,
        "WEB",
        json!({
            "kind": "network_attempt_result",
            "timestamp": timestamp(),
            "tool": tool,
            "requested_url": requested_url,
            "final_url": final_url,
            "backend": backend.name(),
            "provider": provider,
            "http_status": http_status,
            "content_type": content_type,
            "redirect_count": redirect_count,
            "elapsed_ms": elapsed.as_millis() as u64,
            "network_downloaded_bytes": network_downloaded_bytes,
            "raw_body_bytes": raw_body_bytes,
            "rendered_bytes": Value::Null,
            "returned_bytes": Value::Null,
            "renderer_used": Value::Null,
            "returned_truncated": Value::Null,
            "download_limit_hit": download_limit_hit,
            "outcome": outcome,
            "failure_stage": failure_stage,
            "failure_reason": failure_reason,
            "timeout_or_limit": timeout_or_limit,
            "process_exit_code": process_exit_code,
            "process_signal": process_signal,
        }),
    );
}

fn log_tool_accounting(
    runtime: &WebRuntime,
    tool: &str,
    retrieval: &Retrieval,
    renderer: Option<&str>,
    rendered_bytes: Option<u64>,
    returned_bytes: Option<u64>,
    returned_truncated: Option<bool>,
    outcome: &str,
    failure_stage: Option<&str>,
    failure_reason: Option<&str>,
    timeout_or_limit: Option<&str>,
    postprocess_exit_code: Option<i32>,
    postprocess_signal: Option<i32>,
) {
    write_json_record(
        &runtime.log,
        "WEB",
        json!({
            "kind": "tool_accounting",
            "timestamp": timestamp(),
            "tool": tool,
            "requested_url": retrieval.requested.network_url.as_str(),
            "final_url": retrieval.final_url.network_url.as_str(),
            "backend": retrieval.backend.name(),
            "provider": Value::Null,
            "http_status": retrieval.status,
            "content_type": retrieval.content_type.as_deref(),
            "redirect_count": retrieval.redirect_count,
            "elapsed_ms": retrieval.elapsed.as_millis() as u64,
            "network_downloaded_bytes": retrieval.network_downloaded_bytes,
            "raw_body_bytes": retrieval.raw_body_bytes,
            "rendered_bytes": rendered_bytes,
            "returned_bytes": returned_bytes,
            "download_limit_hit": retrieval.download_limit_hit,
            "renderer_used": renderer,
            "returned_truncated": returned_truncated,
            "outcome": outcome,
            "failure_stage": failure_stage,
            "failure_reason": failure_reason,
            "timeout_or_limit": timeout_or_limit,
            "process_exit_code": retrieval.process_exit_code,
            "process_signal": retrieval.process_signal,
            "postprocess_exit_code": postprocess_exit_code,
            "postprocess_signal": postprocess_signal,
        }),
    );
}

fn retrieve_with_status_policy(
    runtime: &Arc<WebRuntime>,
    tool: &'static str,
    raw_url: &str,
    backend: Backend,
    return_http_errors: bool,
    operation_timeout: Duration,
    redirect_guard: Option<&dyn Fn(&ParsedUrl) -> bool>,
    provider: Option<&str>,
    cancel: &CancellationToken,
) -> Result<(Retrieval, WebLease), WebExecution> {
    let requested = ParsedUrl::parse(raw_url)
        .map_err(|error| WebExecution::simple_error("INVALID_ARGUMENTS", error))?;
    let initial_key = failure_key(tool, &requested);
    let log_target = redact_url_for_log(&requested);
    let lease = runtime.begin(tool, initial_key.clone(), &requested.host, &log_target)?;
    let started = Instant::now();
    let deadline = started + operation_timeout;
    let mut current = requested.clone();
    let mut redirects = 0usize;
    let mut remaining_body = WEB_MAX_BODY_BYTES;
    let operation_key = initial_key;
    let mut network_downloaded_bytes = 0u64;
    let mut last_status = None;
    let mut last_content_type: Option<String> = None;
    let mut last_raw_body_bytes = 0u64;
    let mut last_exit_code = None;
    let mut last_signal = None;
    let mut download_limit_hit = false;
    let mut last_attempted_url = requested.network_url.clone();

    loop {
        if redirects > 0 {
            let redirect_key = failure_key(tool, &current);
            if let Err(blocked) = lease.check_redirect(&redirect_key, &current.host) {
                log_network_attempt_result(
                    runtime, tool, &requested.network_url, Some(&last_attempted_url), backend,
                    provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                    network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                    Some("redirect_interlock"), Some(blocked.code), None, last_exit_code, last_signal,
                );
                return Err(blocked);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let detail = "overall managed operation timeout";
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Failure,
                None,
                detail,
            );
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&last_attempted_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("operation_timeout"), Some(detail), Some("operation_timeout"), last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error("WEB_TIMEOUT", detail));
        }
        last_attempted_url = current.network_url.clone();
        let response = match run_transport_once(
            runtime,
            backend,
            &current,
            remaining_body,
            deadline - now,
            cancel,
        ) {
            Ok(response) => response,
            Err(error) => {
                let disposition = if matches!(error.code, "DEPENDENCY_MISSING" | "WEB_LOCAL_FAILED")
                {
                    AttemptDisposition::Neutral
                } else {
                    AttemptDisposition::Failure
                };
                lease.finish(
                    &operation_key,
                    &current.host,
                    disposition,
                    None,
                    "transport spawn/local execution failure",
                );
                log_network_attempt_result(
                    runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                    provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                    network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                    Some("transport_spawn"), Some(error.code), None, last_exit_code, last_signal,
                );
                return Err(error);
            }
        };
        let response_downloaded_bytes = response
            .output
            .stdout
            .as_ref()
            .map(|capture| capture.total_bytes)
            .unwrap_or(0);
        network_downloaded_bytes = network_downloaded_bytes.saturating_add(response_downloaded_bytes);
        last_status = response.header.status;
        last_content_type = content_type(&response.header);
        last_raw_body_bytes = response.body.len() as u64;
        last_exit_code = response.output.exit_code;
        last_signal = response.output.signal;
        download_limit_hit |= response.output.stdout_limit_exceeded;

        let retry_after = parse_retry_after(
            response
                .header
                .headers
                .get("retry-after")
                .map(String::as_str),
        );
        if response.output.cancelled {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Neutral,
                None,
                "cancelled",
            );
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("transport"), Some("managed web request cancelled"), None, last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error(
                "CANCELLED",
                "managed web request cancelled",
            ));
        }
        if response.output.stdout_limit_exceeded {
            let status = response.header.status.unwrap_or(0);
            let response_type = content_type(&response.header);
            let final_url = current.network_url.clone();
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::CourtesyLimit,
                retry_after,
                "response body limit exceeded",
            );
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, true, "failure",
                Some("download"), Some("response body limit exceeded"), Some("download_limit"), last_exit_code, last_signal,
            );
            return Err(WebExecution::error(
                "RESPONSE_BODY_LIMIT",
                json!({
                    "ok": false,
                    "error": {"code": "RESPONSE_BODY_LIMIT", "message": format!("response exceeded the {} byte managed body limit", WEB_MAX_BODY_BYTES)},
                    "requested_url": requested.network_url,
                    "final_url": final_url,
                    "http_status": status,
                    "content_type": response_type,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "backend": backend.name(),
                    "incomplete": true,
                    "body_limit_bytes": WEB_MAX_BODY_BYTES,
                }),
            ));
        }
        if response.output.timed_out {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Failure,
                retry_after,
                "transport timeout",
            );
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("transport_timeout"), Some("managed web request timed out"), Some("transport_timeout"), last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error(
                "WEB_TIMEOUT",
                "managed web request timed out",
            ));
        }
        if response.output.stderr.read_error.is_some()
            || response
                .output
                .stdout
                .as_ref()
                .is_some_and(|capture| capture.read_error.is_some())
            || !response.output.process_group_cleaned
        {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Failure,
                retry_after,
                "transport process/capture failure",
            );
            let reason = process_failure_text(&response.output);
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("transport_capture"), Some(&reason), None, last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error(
                "WEB_TRANSPORT_FAILED",
                reason,
            ));
        }
        let stderr_text = String::from_utf8_lossy(&response.output.stderr.bytes);
        if looks_incompatible(&stderr_text) {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Neutral,
                None,
                "installed transport is incompatible",
            );
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("transport_invocation"), Some("installed transport is incompatible"), None, last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error(
                "DEPENDENCY_INCOMPATIBLE",
                format!(
                    "installed {} does not support the managed invocation: {}",
                    backend.name(),
                    stderr_text.trim()
                ),
            ));
        }
        let stderr_lower = stderr_text.to_ascii_lowercase();
        let utility_timed_out = (backend == Backend::Curl && response.output.exit_code == Some(28))
            || stderr_lower.contains("timed out")
            || stderr_lower.contains("timeout");
        if utility_timed_out {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Failure,
                retry_after,
                "transport utility reported timeout",
            );
            let reason = process_failure_text(&response.output);
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("transport_timeout"), Some(&reason), Some("transport_timeout"), last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error(
                "WEB_TIMEOUT",
                reason,
            ));
        }
        let Some(status) = response.header.status else {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Failure,
                retry_after,
                "no HTTP status received",
            );
            let reason = process_failure_text(&response.output);
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, last_status, last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("http_headers"), Some(&reason), None, last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error(
                "WEB_TRANSPORT_FAILED",
                reason,
            ));
        };
        if (300..400).contains(&status) {
            let Some(location) = response.header.headers.get("location") else {
                lease.finish(
                    &operation_key,
                    &current.host,
                    AttemptDisposition::Failure,
                    retry_after,
                    "redirect missing Location header",
                );
                let reason = format!("HTTP {status} redirect did not provide a Location header");
                log_network_attempt_result(
                    runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                    provider, Some(status), last_content_type.as_deref(), redirects, started.elapsed(),
                    network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                    Some("redirect"), Some(&reason), None, last_exit_code, last_signal,
                );
                return Err(WebExecution::simple_error(
                    "WEB_REDIRECT_FAILED",
                    reason,
                ));
            };
            if redirects >= WEB_MAX_REDIRECTS {
                lease.finish(
                    &operation_key,
                    &current.host,
                    AttemptDisposition::Failure,
                    retry_after,
                    "redirect limit exceeded",
                );
                let reason = format!("redirect limit of {WEB_MAX_REDIRECTS} exceeded");
                log_network_attempt_result(
                    runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                    provider, Some(status), last_content_type.as_deref(), redirects, started.elapsed(),
                    network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                    Some("redirect"), Some(&reason), Some("redirect_limit"), last_exit_code, last_signal,
                );
                return Err(WebExecution::simple_error(
                    "WEB_REDIRECT_LIMIT",
                    reason,
                ));
            }
            remaining_body = remaining_body.saturating_sub(response.body.len());
            let next = match current.resolve(location) {
                Ok(url) => url,
                Err(error) => {
                    lease.finish(
                        &operation_key,
                        &current.host,
                        AttemptDisposition::Failure,
                        retry_after,
                        "invalid redirect destination",
                    );
                    log_network_attempt_result(
                        runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                        provider, Some(status), last_content_type.as_deref(), redirects, started.elapsed(),
                        network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                        Some("redirect"), Some(&error), None, last_exit_code, last_signal,
                    );
                    return Err(WebExecution::simple_error("WEB_REDIRECT_FAILED", error));
                }
            };
            if redirect_guard.is_some_and(|guard| !guard(&next)) {
                let detail = format!(
                    "redirect destination hostname {} rejected by redirect policy",
                    next.host
                );
                lease.finish(
                    &operation_key,
                    &current.host,
                    AttemptDisposition::Failure,
                    retry_after,
                    &detail,
                );
                log_network_attempt_result(
                    runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                    provider, Some(status), last_content_type.as_deref(), redirects, started.elapsed(),
                    network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                    Some("redirect_policy"), Some(&detail), None, last_exit_code, last_signal,
                );
                return Err(WebExecution::error(
                    "WEB_REDIRECT_REJECTED",
                    json!({
                        "ok": false,
                        "error": {"code": "WEB_REDIRECT_REJECTED", "message": detail},
                        "http_status": status,
                        "redirect_hostname": next.host,
                    }),
                ));
            }
            current = next;
            redirects += 1;
            continue;
        }
        if status >= 400 && !return_http_errors {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Failure,
                retry_after,
                &format!("HTTP error {status}"),
            );
            let reason = format!("HTTP error response: {status}");
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, Some(status), last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("http_status"), Some(&reason), None, last_exit_code, last_signal,
            );
            return Err(WebExecution::error(
                "HTTP_ERROR",
                json!({
                    "ok": false,
                    "error": {"code": "HTTP_ERROR", "message": format!("HTTP error response: {status}")},
                    "tool": tool,
                    "url": raw_url,
                    "final_url": current.network_url,
                    "http_status": status,
                    "backend": backend.name(),
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }),
            ));
        }
        if response.output.exit_code != Some(0) && !(return_http_errors && status >= 400) {
            lease.finish(
                &operation_key,
                &current.host,
                AttemptDisposition::Failure,
                retry_after,
                "incomplete or failed transport",
            );
            let reason = process_failure_text(&response.output);
            log_network_attempt_result(
                runtime, tool, &requested.network_url, Some(&current.network_url), backend,
                provider, Some(status), last_content_type.as_deref(), redirects, started.elapsed(),
                network_downloaded_bytes, last_raw_body_bytes, download_limit_hit, "failure",
                Some("transport_exit"), Some(&reason), None, last_exit_code, last_signal,
            );
            return Err(WebExecution::simple_error(
                "WEB_TRANSPORT_FAILED",
                reason,
            ));
        }
        let elapsed = started.elapsed();
        let response_type = content_type(&response.header);
        let raw_body_bytes = response.body.len() as u64;
        log_network_attempt_result(
            runtime, tool, &requested.network_url, Some(&current.network_url), backend,
            provider, Some(status), response_type.as_deref(), redirects, elapsed,
            network_downloaded_bytes, raw_body_bytes, download_limit_hit, "success",
            None, None, None, response.output.exit_code, response.output.signal,
        );
        return Ok((
            Retrieval {
                requested,
                final_url: current.clone(),
                status,
                content_type: response_type,
                body: response.body,
                backend,
                elapsed,
                retry_after,
                active_key: operation_key,
                active_host: current.host.clone(),
                redirect_count: redirects,
                network_downloaded_bytes,
                raw_body_bytes,
                download_limit_hit,
                process_exit_code: response.output.exit_code,
                process_signal: response.output.signal,
            },
            lease,
        ));
    }
}

fn retrieve(
    runtime: &Arc<WebRuntime>,
    tool: &'static str,
    raw_url: &str,
    backend: Backend,
    cancel: &CancellationToken,
) -> Result<(Retrieval, WebLease), WebExecution> {
    retrieve_with_status_policy(
        runtime,
        tool,
        raw_url,
        backend,
        false,
        Duration::from_secs(WEB_OPERATION_TIMEOUT_SECONDS),
        None,
        None,
        cancel,
    )
}

fn retrieve_for_search(
    runtime: &Arc<WebRuntime>,
    provider: SearchProvider,
    raw_url: &str,
    backend: Backend,
    operation_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(Retrieval, WebLease), WebExecution> {
    let provider_redirect_guard = |url: &ParsedUrl| provider.owns_hostname(&url.host);
    retrieve_with_status_policy(
        runtime,
        "web_search",
        raw_url,
        backend,
        true,
        operation_timeout,
        Some(&provider_redirect_guard),
        Some(provider.name()),
        cancel,
    )
}

pub(crate) fn raw_retrieve(
    runtime: &Arc<WebRuntime>,
    tool: &'static str,
    raw_url: &str,
    backend: Backend,
    cancel: &CancellationToken,
) -> WebExecution {
    let (retrieval, lease) = match retrieve(runtime, tool, raw_url, backend, cancel) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !is_textual(retrieval.content_type.as_deref(), &retrieval.body) {
        log_tool_accounting(
            runtime,
            tool,
            &retrieval,
            None,
            None,
            Some(0),
            None,
            "failure",
            Some("post_processing"),
            Some("binary or unsupported response content"),
            None,
            None,
            None,
        );
        lease.finish(
            &retrieval.active_key,
            &retrieval.active_host,
            AttemptDisposition::Neutral,
            None,
            "unsupported content after successful retrieval",
        );
        return WebExecution::error(
            "UNSUPPORTED_CONTENT",
            json!({
                "ok": false,
                "error": {"code": "UNSUPPORTED_CONTENT", "message": "binary or unsupported response content"},
                "requested_url": retrieval.requested.network_url,
                "final_url": retrieval.final_url.network_url,
                "http_status": retrieval.status,
                "content_type": retrieval.content_type,
                "backend": backend.name(),
                "elapsed_ms": retrieval.elapsed.as_millis() as u64,
            }),
        );
    }
    let (content, returned_truncated) = truncate_utf8(&retrieval.body, WEB_MAX_RETURN_BYTES);
    log_tool_accounting(
        runtime,
        tool,
        &retrieval,
        None,
        None,
        Some(content.as_bytes().len() as u64),
        Some(returned_truncated),
        "success",
        None,
        None,
        None,
        None,
        None,
    );
    lease.finish(
        &retrieval.active_key,
        &retrieval.active_host,
        AttemptDisposition::Success,
        None,
        "retrieval succeeded",
    );
    WebExecution::success(json!({
        "ok": true,
        "requested_url": retrieval.requested.network_url,
        "final_url": retrieval.final_url.network_url,
        "http_status": retrieval.status,
        "content_type": retrieval.content_type,
        "elapsed_ms": retrieval.elapsed.as_millis() as u64,
        "backend": backend.name(),
        "content": content,
        "returned_truncated": returned_truncated,
        "incomplete": returned_truncated,
    }))
}

struct LynxRender {
    content: String,
    rendered_bytes: u64,
    truncated: bool,
}

struct LynxFailure {
    error: WebExecution,
    rendered_bytes: Option<u64>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    timeout_or_limit: Option<&'static str>,
}

fn run_lynx(
    runtime: &WebRuntime,
    body: Vec<u8>,
    remaining: Duration,
    cancel: &CancellationToken,
) -> Result<LynxRender, LynxFailure> {
    if !executable_available("lynx") {
        return Err(LynxFailure {
            error: WebExecution::simple_error(
                "HTML_EXTRACTION_DEPENDENCY_MISSING",
                "HTML extraction requires installed executable: lynx",
            ),
            rendered_bytes: None,
            exit_code: None,
            signal: None,
            timeout_or_limit: None,
        });
    }
    let output = match run_process(
        ProcessSpec {
            executable: "lynx".into(),
            args: vec![
                "-stdin".into(),
                "-dump".into(),
                "-nolist".into(),
                "-force_html".into(),
                "-restrictions=all".into(),
            ],
            cwd: runtime.cwd.clone(),
            stdin_bytes: Some(body),
            stdout: StdoutSpec::Capture {
                limit: WEB_MAX_RETURN_BYTES,
                terminate_on_limit: false,
            },
            stderr_limit: WEB_STDERR_MAX_BYTES,
            timeout: remaining,
        },
        cancel,
    ) {
        Ok(output) => output,
        Err(error) => {
            return Err(LynxFailure {
                error: WebExecution::simple_error(
                    if error.error.kind() == std::io::ErrorKind::NotFound {
                        "HTML_EXTRACTION_DEPENDENCY_MISSING"
                    } else {
                        "HTML_EXTRACTION_FAILED"
                    },
                    error.error,
                ),
                rendered_bytes: None,
                exit_code: None,
                signal: None,
                timeout_or_limit: None,
            })
        }
    };
    let rendered_bytes = output
        .stdout
        .as_ref()
        .map(|capture| capture.total_bytes);
    let exit_code = output.exit_code;
    let signal = output.signal;
    if output.cancelled {
        return Err(LynxFailure {
            error: WebExecution::simple_error("CANCELLED", "HTML extraction cancelled"),
            rendered_bytes,
            exit_code,
            signal,
            timeout_or_limit: None,
        });
    }
    if output.timed_out {
        return Err(LynxFailure {
            error: WebExecution::simple_error(
                "HTML_EXTRACTION_FAILED",
                "HTML extraction timed out",
            ),
            rendered_bytes,
            exit_code,
            signal,
            timeout_or_limit: Some("renderer_timeout"),
        });
    }
    if output.exit_code != Some(0)
        || output.stderr.read_error.is_some()
        || output
            .stdout
            .as_ref()
            .is_some_and(|capture| capture.read_error.is_some())
        || output.stdin_error.is_some()
        || !output.process_group_cleaned
    {
        return Err(LynxFailure {
            error: WebExecution::simple_error(
                "HTML_EXTRACTION_FAILED",
                process_failure_text(&output),
            ),
            rendered_bytes,
            exit_code,
            signal,
            timeout_or_limit: None,
        });
    }
    let capture = output.stdout.as_ref();
    let bytes = capture
        .map(|value| value.bytes.as_slice())
        .unwrap_or_default();
    let truncated = capture.is_some_and(|value| value.truncated);
    Ok(LynxRender {
        content: String::from_utf8_lossy(bytes).into_owned(),
        rendered_bytes: rendered_bytes.unwrap_or(0),
        truncated,
    })
}

pub(crate) fn fetch_url(
    runtime: &Arc<WebRuntime>,
    raw_url: &str,
    backend: Backend,
    cancel: &CancellationToken,
) -> WebExecution {
    let operation_started = Instant::now();
    let (retrieval, lease) = match retrieve(runtime, "fetch_url", raw_url, backend, cancel) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !is_textual(retrieval.content_type.as_deref(), &retrieval.body) {
        log_tool_accounting(
            runtime,
            "fetch_url",
            &retrieval,
            None,
            None,
            Some(0),
            None,
            "failure",
            Some("post_processing"),
            Some("fetch_url supports readable text, JSON, and HTML only"),
            None,
            None,
            None,
        );
        lease.finish(
            &retrieval.active_key,
            &retrieval.active_host,
            AttemptDisposition::Neutral,
            None,
            "unsupported content after successful retrieval",
        );
        return WebExecution::error(
            "UNSUPPORTED_CONTENT",
            json!({
                "ok": false,
                "error": {"code": "UNSUPPORTED_CONTENT", "message": "fetch_url supports readable text, JSON, and HTML only"},
                "requested_url": retrieval.requested.network_url,
                "final_url": retrieval.final_url.network_url,
                "http_status": retrieval.status,
                "content_type": retrieval.content_type,
                "backend": backend.name(),
                "elapsed_ms": retrieval.elapsed.as_millis() as u64,
            }),
        );
    }

    let (rendered, rendered_bytes, extraction_truncated, renderer_used) =
        if is_html(retrieval.content_type.as_deref()) {
            let total = Duration::from_secs(WEB_OPERATION_TIMEOUT_SECONDS);
            let remaining = total.saturating_sub(operation_started.elapsed());
            match run_lynx(runtime, retrieval.body.clone(), remaining, cancel) {
                Ok(value) => (value.content, value.rendered_bytes, value.truncated, "lynx"),
                Err(failure) => {
                    let reason = web_error_reason(&failure.error);
                    log_tool_accounting(
                        runtime,
                        "fetch_url",
                        &retrieval,
                        Some("lynx"),
                        failure.rendered_bytes,
                        Some(0),
                        None,
                        "failure",
                        Some("renderer"),
                        Some(&reason),
                        failure.timeout_or_limit,
                        failure.exit_code,
                        failure.signal,
                    );
                    lease.finish(
                        &retrieval.active_key,
                        &retrieval.active_host,
                        AttemptDisposition::Neutral,
                        None,
                        "local HTML extraction failure",
                    );
                    return failure.error;
                }
            }
        } else {
            let content = String::from_utf8_lossy(&retrieval.body).into_owned();
            let rendered_bytes = content.as_bytes().len() as u64;
            (content, rendered_bytes, false, "direct_text_json")
        };
    let (content, content_truncated) = truncate_utf8(rendered.as_bytes(), WEB_MAX_RETURN_BYTES);
    let returned_truncated = extraction_truncated || content_truncated;
    log_tool_accounting(
        runtime,
        "fetch_url",
        &retrieval,
        Some(renderer_used),
        Some(rendered_bytes),
        Some(content.as_bytes().len() as u64),
        Some(returned_truncated),
        "success",
        None,
        None,
        None,
        None,
        None,
    );
    lease.finish(
        &retrieval.active_key,
        &retrieval.active_host,
        AttemptDisposition::Success,
        None,
        "fetch_url succeeded",
    );
    WebExecution::success(json!({
        "ok": true,
        "requested_url": retrieval.requested.network_url,
        "final_url": retrieval.final_url.network_url,
        "http_status": retrieval.status,
        "content_type": retrieval.content_type,
        "elapsed_ms": operation_started.elapsed().as_millis() as u64,
        "backend": backend.name(),
        "content": content,
        "returned_truncated": returned_truncated,
        "incomplete": returned_truncated,
    }))
}

const SEARCH_PARSER_PY: &str = r#"
import base64, json, sys
from html.parser import HTMLParser
from urllib.parse import parse_qs, urlparse

provider = sys.argv[1]

def normalize_bing_href(href):
    try:
        parsed = urlparse(href)
        if parsed.hostname and (parsed.hostname == 'bing.com' or parsed.hostname.endswith('.bing.com')) and parsed.path == '/ck/a':
            encoded = parse_qs(parsed.query).get('u', [''])[0]
            if encoded.startswith('a1'):
                encoded = encoded[2:]
            if encoded:
                padded = encoded + ('=' * (-len(encoded) % 4))
                decoded = base64.urlsafe_b64decode(padded).decode('utf-8', 'strict')
                if decoded.startswith(('http://', 'https://')):
                    return decoded
    except Exception:
        pass
    return href

class Parser(HTMLParser):
    def __init__(self, provider):
        super().__init__(convert_charrefs=True)
        self.provider = provider
        self.results = []
        self.current = None
        self.capture_title = False
        self.capture_snippet = False
        self.snippet_tag = None
        self.brave_result_depth = 0
        self.brave_anchor_href = None
        self.in_bing_result = False
        self.in_bing_h2 = False
        self.google_result_depth = 0
        self.google_anchor_href = None
        self.page_text = []

    def _classes(self, attrs):
        return set(dict(attrs).get('class', '').split())

    def _attrs(self, attrs):
        return dict(attrs)

    def _begin_result(self, href):
        if self.current and self.current.get('href') and self.current.get('title'):
            self.results.append(self.current)
        self.current = {'title': '', 'href': href or '', 'snippet': ''}

    def _finish_result(self):
        if self.current and self.current.get('href') and self.current.get('title'):
            self.results.append(self.current)
        self.current = None
        self.capture_title = False
        self.capture_snippet = False
        self.snippet_tag = None

    def handle_starttag(self, tag, attrs):
        attr = self._attrs(attrs)
        classes = self._classes(attrs)

        if self.provider == 'brave':
            testid = attr.get('data-testid', '')
            if tag == 'div' and classes.intersection({'snippet', 'result'}) and self.brave_result_depth == 0:
                self._finish_result()
                self.brave_result_depth = 1
            elif self.brave_result_depth > 0 and tag == 'div':
                self.brave_result_depth += 1

            if tag == 'a' and attr.get('href'):
                self.brave_anchor_href = attr.get('href')
            if tag == 'a' and attr.get('href') and (
                'result-header' in testid or
                'result-title' in testid or
                'result-header' in classes or
                'result-header-link' in classes or
                'result-title' in classes
            ):
                self._begin_result(attr.get('href'))
                self.capture_title = True
            elif tag in ('h2', 'h3') and self.brave_result_depth > 0 and self.brave_anchor_href and self.current is None:
                self._begin_result(self.brave_anchor_href)
                self.capture_title = True
            elif self.current is not None and classes.intersection({
                'snippet', 'snippet-description', 'description', 'result-snippet'
            }):
                self.capture_snippet = True
                self.snippet_tag = tag

        elif self.provider == 'bing':
            if tag == 'li' and 'b_algo' in classes:
                self._finish_result()
                self.in_bing_result = True
            elif self.in_bing_result and tag == 'h2':
                self.in_bing_h2 = True
            elif self.in_bing_h2 and tag == 'a' and attr.get('href'):
                self._begin_result(normalize_bing_href(attr.get('href')))
                self.capture_title = True
            elif self.current is not None and self.in_bing_result and tag == 'p':
                self.capture_snippet = True
                self.snippet_tag = tag

        elif self.provider == 'google':
            if tag == 'div' and classes.intersection({'g', 'tF2Cxc'}) and self.google_result_depth == 0:
                self._finish_result()
                self.google_result_depth = 1
            elif self.google_result_depth > 0:
                if tag == 'div':
                    self.google_result_depth += 1
                if tag == 'a' and attr.get('href'):
                    self.google_anchor_href = attr.get('href')
                elif tag == 'h3' and self.google_anchor_href:
                    self._begin_result(self.google_anchor_href)
                    self.capture_title = True
                if self.current is not None and classes.intersection({'VwiC3b', 'aCOpRe', 'IsZvec'}):
                    self.capture_snippet = True
                    self.snippet_tag = tag

    def handle_endtag(self, tag):
        if tag == 'a' and self.capture_title:
            self.capture_title = False
        if tag == 'a':
            if self.provider == 'brave':
                self.brave_anchor_href = None
            elif self.provider == 'google':
                self.google_anchor_href = None
        if self.capture_snippet and tag == self.snippet_tag:
            self.capture_snippet = False
            self.snippet_tag = None

        if self.provider == 'brave' and tag == 'div' and self.brave_result_depth > 0:
            self.brave_result_depth -= 1
            if self.brave_result_depth == 0:
                self._finish_result()
        elif self.provider == 'bing':
            if tag == 'h2':
                self.in_bing_h2 = False
            elif tag == 'li' and self.in_bing_result:
                self._finish_result()
                self.in_bing_result = False
        elif self.provider == 'google' and tag == 'div' and self.google_result_depth > 0:
            self.google_result_depth -= 1
            if self.google_result_depth == 0:
                self._finish_result()

    def handle_data(self, data):
        text = ' '.join(data.split())
        if not text:
            return
        self.page_text.append(text)
        if self.current is not None:
            if self.capture_title:
                self.current['title'] += (' ' if self.current['title'] else '') + text
            elif self.capture_snippet:
                self.current['snippet'] += (' ' if self.current['snippet'] else '') + text

    def close(self):
        super().close()
        self._finish_result()

html = sys.stdin.buffer.read().decode('utf-8', 'replace')
p = Parser(provider)
try:
    p.feed(html)
    p.close()
except Exception as exc:
    print(json.dumps({'kind':'parse_error','message':str(exc)}))
    sys.exit(0)

combined = ' '.join(p.page_text).lower()
challenge_phrases = (
    'captcha', 'verify you are human', 'verify you are a human',
    'unusual traffic', 'automated queries', 'robot check',
    'are you a robot', 'security challenge'
)
access_phrases = ('access denied', 'permission denied', 'request forbidden')
no_result_phrases = (
    'no results found', 'there are no results for',
    'did not match any documents', 'no web results'
)

if any(phrase in combined for phrase in challenge_phrases):
    print(json.dumps({'kind':'challenge'}))
elif any(phrase in combined for phrase in access_phrases):
    print(json.dumps({'kind':'access_denied'}))
elif p.results:
    print(json.dumps({'kind':'results','results':p.results}, ensure_ascii=False))
elif any(phrase in combined for phrase in no_result_phrases):
    print(json.dumps({'kind':'no_results'}))
else:
    print(json.dumps({'kind':'unrecognized'}))
"#;

fn run_search_parser(
    runtime: &WebRuntime,
    provider: SearchProvider,
    html: Vec<u8>,
    remaining: Duration,
    cancel: &CancellationToken,
) -> Result<Value, WebExecution> {
    if !executable_available("python3") {
        return Err(WebExecution::simple_error(
            "SEARCH_EXTRACTION_DEPENDENCY_MISSING",
            "search extraction requires python3 with the standard-library html.parser",
        ));
    }
    let output = run_process(
        ProcessSpec {
            executable: "python3".into(),
            args: vec![
                "-I".into(),
                "-c".into(),
                SEARCH_PARSER_PY.into(),
                provider.name().into(),
            ],
            cwd: runtime.cwd.clone(),
            stdin_bytes: Some(html),
            stdout: StdoutSpec::Capture {
                limit: SEARCH_PARSER_MAX_BYTES,
                terminate_on_limit: true,
            },
            stderr_limit: WEB_STDERR_MAX_BYTES,
            timeout: remaining,
        },
        cancel,
    )
    .map_err(|error| {
        WebExecution::simple_error(
            if error.error.kind() == std::io::ErrorKind::NotFound {
                "SEARCH_EXTRACTION_DEPENDENCY_MISSING"
            } else {
                "SEARCH_EXTRACTION_FAILED"
            },
            error.error,
        )
    })?;
    if output.cancelled {
        return Err(WebExecution::simple_error(
            "CANCELLED",
            "search extraction cancelled",
        ));
    }
    if output.timed_out
        || output.stdout_limit_exceeded
        || output.exit_code != Some(0)
        || output.stderr.read_error.is_some()
        || output
            .stdout
            .as_ref()
            .is_some_and(|capture| capture.read_error.is_some())
        || output.stdin_error.is_some()
        || !output.process_group_cleaned
    {
        return Err(WebExecution::simple_error(
            "SEARCH_EXTRACTION_FAILED",
            process_failure_text(&output),
        ));
    }
    let stdout = output
        .stdout
        .as_ref()
        .map(|capture| capture.bytes.as_slice())
        .unwrap_or_default();
    serde_json::from_slice(stdout).map_err(|error| {
        WebExecution::simple_error(
            "SEARCH_EXTRACTION_FAILED",
            format!("search parser returned invalid JSON: {error}"),
        )
    })
}

#[derive(Clone, Debug)]
struct ProviderFailure {
    provider: &'static str,
    hostname: &'static str,
    code: &'static str,
    reason: String,
    http_status: Option<u16>,
}

impl ProviderFailure {
    fn as_json(&self) -> Value {
        json!({
            "provider": self.provider,
            "hostname": self.hostname,
            "code": self.code,
            "reason": self.reason,
            "http_status": self.http_status,
        })
    }
}

#[derive(Debug)]
struct ProviderSuccess {
    results: Vec<Value>,
    request_url: String,
    final_url: String,
    http_status: u16,
    content_type: Option<String>,
    elapsed: Duration,
}

enum ProviderAttempt<T> {
    Success(T),
    Failure(ProviderFailure),
    Terminal(WebExecution),
}

enum ProviderChain<T> {
    Success {
        provider: SearchProvider,
        value: T,
        tried: Vec<&'static str>,
    },
    Exhausted {
        failures: Vec<ProviderFailure>,
        tried: Vec<&'static str>,
    },
    Terminal(WebExecution),
}

fn run_provider_chain<T, F>(providers: &[SearchProvider], mut attempt: F) -> ProviderChain<T>
where
    F: FnMut(SearchProvider) -> ProviderAttempt<T>,
{
    let mut failures = Vec::new();
    let mut tried = Vec::new();
    for provider in providers {
        tried.push(provider.name());
        match attempt(*provider) {
            ProviderAttempt::Success(value) => {
                return ProviderChain::Success {
                    provider: *provider,
                    value,
                    tried,
                };
            }
            ProviderAttempt::Failure(failure) => failures.push(failure),
            ProviderAttempt::Terminal(error) => return ProviderChain::Terminal(error),
        }
    }
    ProviderChain::Exhausted { failures, tried }
}

fn web_error_reason(error: &WebExecution) -> String {
    serde_json::from_str::<Value>(&error.content)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|value| value.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| error.code.to_string())
}

fn web_error_http_status(error: &WebExecution) -> Option<u16> {
    serde_json::from_str::<Value>(&error.content)
        .ok()
        .and_then(|value| value.get("http_status").and_then(Value::as_u64))
        .and_then(|status| u16::try_from(status).ok())
}

fn web_error_redirect_hostname(error: &WebExecution) -> Option<String> {
    serde_json::from_str::<Value>(&error.content)
        .ok()
        .and_then(|value| {
            value
                .get("redirect_hostname")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

struct SearchProviderMetrics {
    requested_url: String,
    final_url: String,
    backend: &'static str,
    content_type: Option<String>,
    redirect_count: usize,
    elapsed_ms: u64,
    network_downloaded_bytes: u64,
    raw_body_bytes: u64,
    download_limit_hit: bool,
    process_exit_code: Option<i32>,
    process_signal: Option<i32>,
}

impl SearchProviderMetrics {
    fn from_retrieval(retrieval: &Retrieval) -> Self {
        Self {
            requested_url: retrieval.requested.network_url.clone(),
            final_url: retrieval.final_url.network_url.clone(),
            backend: retrieval.backend.name(),
            content_type: retrieval.content_type.clone(),
            redirect_count: retrieval.redirect_count,
            elapsed_ms: retrieval.elapsed.as_millis() as u64,
            network_downloaded_bytes: retrieval.network_downloaded_bytes,
            raw_body_bytes: retrieval.raw_body_bytes,
            download_limit_hit: retrieval.download_limit_hit,
            process_exit_code: retrieval.process_exit_code,
            process_signal: retrieval.process_signal,
        }
    }
}

fn log_provider_result(
    runtime: &WebRuntime,
    provider: SearchProvider,
    metrics: Option<&SearchProviderMetrics>,
    status: Option<u16>,
    result_count: Option<usize>,
    failure_stage: Option<&str>,
    failure_reason: Option<&str>,
) {
    write_json_record(
        &runtime.log,
        "WEB",
        json!({
            "kind": "search_provider_result",
            "timestamp": timestamp(),
            "tool": "web_search",
            "provider": provider.name(),
            "hostname": provider.hostname(),
            "requested_url": metrics.map(|value| value.requested_url.as_str()),
            "final_url": metrics.map(|value| value.final_url.as_str()),
            "backend": metrics.map(|value| value.backend),
            "status": status,
            "http_status": status,
            "content_type": metrics.and_then(|value| value.content_type.as_deref()),
            "redirect_count": metrics.map(|value| value.redirect_count),
            "elapsed_ms": metrics.map(|value| value.elapsed_ms),
            "network_downloaded_bytes": metrics.map(|value| value.network_downloaded_bytes),
            "raw_body_bytes": metrics.map(|value| value.raw_body_bytes),
            "rendered_bytes": Value::Null,
            "returned_bytes": Value::Null,
            "download_limit_hit": metrics.map(|value| value.download_limit_hit),
            "result_count": result_count,
            "extraction_result_count": result_count,
            "failure_stage": failure_stage,
            "failure_reason": failure_reason,
            "process_exit_code": metrics.and_then(|value| value.process_exit_code),
            "process_signal": metrics.and_then(|value| value.process_signal),
        }),
    );
}

fn provider_failure_from_web(provider: SearchProvider, error: &WebExecution) -> ProviderFailure {
    ProviderFailure {
        provider: provider.name(),
        hostname: provider.hostname(),
        code: error.code,
        reason: web_error_reason(error),
        http_status: None,
    }
}

fn is_terminal_search_stack_error(code: &str) -> bool {
    matches!(
        code,
        "CANCELLED"
            | "DEPENDENCY_MISSING"
            | "DEPENDENCY_INCOMPATIBLE"
            | "WEB_LOCAL_FAILED"
            | "WEB_BUSY"
            | "SEARCH_EXTRACTION_DEPENDENCY_MISSING"
    )
}

fn search_provider(
    runtime: &Arc<WebRuntime>,
    provider: SearchProvider,
    query: &str,
    max_results: usize,
    backend: Backend,
    operation_timeout: Duration,
    cancel: &CancellationToken,
) -> ProviderAttempt<ProviderSuccess> {
    write_json_record(
        &runtime.log,
        "WEB",
        json!({
            "kind": "search_provider_started",
            "timestamp": timestamp(),
            "tool": "web_search",
            "provider": provider.name(),
            "hostname": provider.hostname(),
        }),
    );

    let started = Instant::now();
    let request_url = provider.request_url(query);
    let (retrieval, lease) = match retrieve_for_search(
        runtime,
        provider,
        &request_url,
        backend,
        operation_timeout,
        cancel,
    ) {
        Ok(value) => value,
        Err(error) => {
            if is_terminal_search_stack_error(error.code) {
                log_provider_result(runtime, provider, None, None, None, Some("network"), Some(error.code));
                return ProviderAttempt::Terminal(error);
            }
            let failure = if error.code == "WEB_REDIRECT_REJECTED" {
                ProviderFailure {
                    provider: provider.name(),
                    hostname: provider.hostname(),
                    code: "WEB_SEARCH_PROVIDER_REDIRECT",
                    reason: web_error_reason(&error),
                    http_status: web_error_http_status(&error),
                }
            } else {
                provider_failure_from_web(provider, &error)
            };
            if failure.code == "WEB_SEARCH_PROVIDER_REDIRECT" {
                write_json_record(
                    &runtime.log,
                    "WEB",
                    json!({
                        "kind": "search_provider_redirect_rejected",
                        "timestamp": timestamp(),
                        "tool": "web_search",
                        "provider": provider.name(),
                        "expected_hostname": provider.hostname(),
                        "redirect_hostname": web_error_redirect_hostname(&error),
                        "status": failure.http_status,
                    }),
                );
            }
            let log_reason = if failure.code == "WEB_SEARCH_PROVIDER_REDIRECT" {
                failure.reason.as_str()
            } else {
                failure.code
            };
            log_provider_result(
                runtime,
                provider,
                None,
                failure.http_status,
                None,
                Some("network"),
                Some(log_reason),
            );
            return ProviderAttempt::Failure(failure);
        }
    };
    let provider_metrics = SearchProviderMetrics::from_retrieval(&retrieval);

    if !provider.owns_hostname(&retrieval.final_url.host) {
        let reason = format!(
            "{} search redirected outside the provider domain to {}",
            provider.name(),
            retrieval.final_url.host
        );
        lease.finish(
            &retrieval.active_key,
            &retrieval.active_host,
            AttemptDisposition::Failure,
            retrieval.retry_after,
            &reason,
        );
        write_json_record(
            &runtime.log,
            "WEB",
            json!({
                "kind": "search_provider_redirect_rejected",
                "timestamp": timestamp(),
                "tool": "web_search",
                "provider": provider.name(),
                "expected_hostname": provider.hostname(),
                "final_hostname": retrieval.final_url.host,
                "status": retrieval.status,
                "failure_reason": "redirect left provider-owned hostname boundary",
            }),
        );
        log_provider_result(
            runtime,
            provider,
            Some(&provider_metrics),
            Some(retrieval.status),
            None,
            Some("redirect_policy"),
            Some(&reason),
        );
        return ProviderAttempt::Failure(ProviderFailure {
            provider: provider.name(),
            hostname: provider.hostname(),
            code: "WEB_SEARCH_PROVIDER_REDIRECT",
            reason,
            http_status: Some(retrieval.status),
        });
    }

    match provider.http_action(retrieval.status) {
        ProviderHttpAction::Refused
        | ProviderHttpAction::RateLimited
        | ProviderHttpAction::Failed => {
            let (code, reason) = match provider.http_action(retrieval.status) {
                ProviderHttpAction::Refused => (
                    "WEB_SEARCH_REFUSED",
                    format!(
                        "{} refused the automated search request with HTTP {}",
                        provider.name(),
                        retrieval.status
                    ),
                ),
                ProviderHttpAction::RateLimited => (
                    "WEB_SEARCH_RATE_LIMITED",
                    format!(
                        "{} rate-limited the search request with HTTP {}",
                        provider.name(),
                        retrieval.status
                    ),
                ),
                ProviderHttpAction::Failed => (
                    "WEB_SEARCH_PROVIDER_FAILED",
                    format!("{} returned HTTP {}", provider.name(), retrieval.status),
                ),
                ProviderHttpAction::Parse => unreachable!(),
            };
            lease.finish(
                &retrieval.active_key,
                &retrieval.active_host,
                AttemptDisposition::Failure,
                retrieval.retry_after,
                &reason,
            );
            log_provider_result(
                runtime,
                provider,
                Some(&provider_metrics),
                Some(retrieval.status),
                None,
                Some("http_status"),
                Some(&reason),
            );
            return ProviderAttempt::Failure(ProviderFailure {
                provider: provider.name(),
                hostname: provider.hostname(),
                code,
                reason,
                http_status: Some(retrieval.status),
            });
        }
        ProviderHttpAction::Parse => {}
    }

    if !is_html(retrieval.content_type.as_deref()) {
        let reason = format!("{} returned non-HTML search content", provider.name());
        lease.finish(
            &retrieval.active_key,
            &retrieval.active_host,
            AttemptDisposition::Failure,
            retrieval.retry_after,
            &reason,
        );
        log_provider_result(
            runtime,
            provider,
            Some(&provider_metrics),
            Some(retrieval.status),
            None,
            Some("content_validation"),
            Some(&reason),
        );
        return ProviderAttempt::Failure(ProviderFailure {
            provider: provider.name(),
            hostname: provider.hostname(),
            code: "WEB_SEARCH_EXTRACTION_FAILED",
            reason,
            http_status: Some(retrieval.status),
        });
    }

    let remaining = operation_timeout.saturating_sub(started.elapsed());
    let parsed = match provider.parse_html(runtime, retrieval.body, remaining, cancel) {
        Ok(value) => value,
        Err(error) => {
            if is_terminal_search_stack_error(error.code) {
                lease.finish(
                    &retrieval.active_key,
                    &retrieval.active_host,
                    AttemptDisposition::Neutral,
                    None,
                    "search extraction unavailable or cancelled",
                );
                log_provider_result(
                    runtime,
                    provider,
                    Some(&provider_metrics),
                    Some(retrieval.status),
                    None,
                    Some("extraction"),
                    Some(error.code),
                );
                return ProviderAttempt::Terminal(error);
            }
            let reason = web_error_reason(&error);
            lease.finish(
                &retrieval.active_key,
                &retrieval.active_host,
                AttemptDisposition::Failure,
                retrieval.retry_after,
                "search parser failed",
            );
            log_provider_result(
                runtime,
                provider,
                Some(&provider_metrics),
                Some(retrieval.status),
                None,
                Some("extraction"),
                Some(&reason),
            );
            return ProviderAttempt::Failure(ProviderFailure {
                provider: provider.name(),
                hostname: provider.hostname(),
                code: error.code,
                reason,
                http_status: Some(retrieval.status),
            });
        }
    };

    match parsed.get("kind").and_then(Value::as_str) {
        Some("challenge") => {
            let reason = format!("{} returned a bot challenge", provider.name());
            lease.finish(
                &retrieval.active_key,
                &retrieval.active_host,
                AttemptDisposition::Failure,
                retrieval.retry_after,
                &reason,
            );
            log_provider_result(
                runtime,
                provider,
                Some(&provider_metrics),
                Some(retrieval.status),
                Some(0),
                Some("extraction_classification"),
                Some(&reason),
            );
            ProviderAttempt::Failure(ProviderFailure {
                provider: provider.name(),
                hostname: provider.hostname(),
                code: "WEB_SEARCH_CHALLENGE",
                reason,
                http_status: Some(retrieval.status),
            })
        }
        Some("access_denied") => {
            let reason = format!("{} returned an access-denied page", provider.name());
            lease.finish(
                &retrieval.active_key,
                &retrieval.active_host,
                AttemptDisposition::Failure,
                retrieval.retry_after,
                &reason,
            );
            log_provider_result(
                runtime,
                provider,
                Some(&provider_metrics),
                Some(retrieval.status),
                Some(0),
                Some("extraction_classification"),
                Some(&reason),
            );
            ProviderAttempt::Failure(ProviderFailure {
                provider: provider.name(),
                hostname: provider.hostname(),
                code: "WEB_SEARCH_ACCESS_DENIED",
                reason,
                http_status: Some(retrieval.status),
            })
        }
        Some("no_results") => {
            lease.finish(
                &retrieval.active_key,
                &retrieval.active_host,
                AttemptDisposition::Success,
                None,
                "recognized no-results page",
            );
            log_provider_result(runtime, provider, Some(&provider_metrics), Some(retrieval.status), Some(0), None, None);
            ProviderAttempt::Success(ProviderSuccess {
                results: Vec::new(),
                request_url,
                final_url: retrieval.final_url.network_url,
                http_status: retrieval.status,
                content_type: retrieval.content_type,
                elapsed: started.elapsed(),
            })
        }
        Some("results") => {
            let mut results = Vec::new();
            if let Some(items) = parsed.get("results").and_then(Value::as_array) {
                for item in items {
                    if results.len() >= max_results {
                        break;
                    }
                    let title = item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let href = item
                        .get("href")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if title.is_empty() || href.is_empty() {
                        continue;
                    }
                    let Some(url) = provider.destination(href) else {
                        continue;
                    };
                    let snippet = item
                        .get("snippet")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    results.push(json!({
                        "title": bounded_text(title, 1024),
                        "url": bounded_text(&url, 8192),
                        "snippet": if snippet.is_empty() {
                            Value::Null
                        } else {
                            Value::String(bounded_text(snippet, 4096))
                        },
                        "provider": provider.name(),
                    }));
                }
            }
            if results.is_empty() {
                let reason = format!(
                    "{} result markup contained no usable HTTP(S) results",
                    provider.name()
                );
                lease.finish(
                    &retrieval.active_key,
                    &retrieval.active_host,
                    AttemptDisposition::Failure,
                    retrieval.retry_after,
                    &reason,
                );
                log_provider_result(
                    runtime,
                    provider,
                    Some(&provider_metrics),
                    Some(retrieval.status),
                    Some(0),
                    Some("extraction"),
                    Some(&reason),
                );
                return ProviderAttempt::Failure(ProviderFailure {
                    provider: provider.name(),
                    hostname: provider.hostname(),
                    code: "WEB_SEARCH_EXTRACTION_FAILED",
                    reason,
                    http_status: Some(retrieval.status),
                });
            }
            lease.finish(
                &retrieval.active_key,
                &retrieval.active_host,
                AttemptDisposition::Success,
                None,
                "search succeeded",
            );
            log_provider_result(
                runtime,
                provider,
                Some(&provider_metrics),
                Some(retrieval.status),
                Some(results.len()),
                None,
                None,
            );
            ProviderAttempt::Success(ProviderSuccess {
                results,
                request_url,
                final_url: retrieval.final_url.network_url,
                http_status: retrieval.status,
                content_type: retrieval.content_type,
                elapsed: started.elapsed(),
            })
        }
        Some("parse_error") | Some("unrecognized") | _ => {
            let reason = format!(
                "{} returned unrecognized or malformed search markup",
                provider.name()
            );
            lease.finish(
                &retrieval.active_key,
                &retrieval.active_host,
                AttemptDisposition::Failure,
                retrieval.retry_after,
                &reason,
            );
            log_provider_result(
                runtime,
                provider,
                Some(&provider_metrics),
                Some(retrieval.status),
                Some(0),
                Some("extraction"),
                Some(&reason),
            );
            ProviderAttempt::Failure(ProviderFailure {
                provider: provider.name(),
                hostname: provider.hostname(),
                code: "WEB_SEARCH_EXTRACTION_FAILED",
                reason,
                http_status: Some(retrieval.status),
            })
        }
    }
}

pub(crate) fn web_search(
    runtime: &Arc<WebRuntime>,
    query: &str,
    max_results: usize,
    provider_names: &[String],
    backend: Backend,
    cancel: &CancellationToken,
) -> WebExecution {
    if !executable_available("python3") {
        return WebExecution::simple_error(
            "SEARCH_EXTRACTION_DEPENDENCY_MISSING",
            "search extraction requires python3 with the standard library",
        );
    }
    let mut providers = Vec::with_capacity(provider_names.len());
    for name in provider_names {
        let Some(provider) = SearchProvider::from_name(name) else {
            return WebExecution::simple_error(
                "WEB_SEARCH_CONFIG_INVALID",
                format!("invalid configured search provider: {name}"),
            );
        };
        providers.push(provider);
    }
    if providers.is_empty() {
        return WebExecution::simple_error(
            "WEB_SEARCH_CONFIG_INVALID",
            "configured search provider chain is empty",
        );
    }

    let provider_attempt_order = providers
        .iter()
        .map(|provider| provider.name())
        .collect::<Vec<_>>();
    write_json_record(
        &runtime.log,
        "WEB",
        json!({
            "kind": "search_chain_started",
            "timestamp": timestamp(),
            "tool": "web_search",
            "backend": backend.name(),
            "provider_attempt_order": provider_attempt_order.as_slice(),
        }),
    );

    let chain_started = Instant::now();
    let chain_timeout = Duration::from_secs(WEB_OPERATION_TIMEOUT_SECONDS);
    match run_provider_chain(&providers, |provider| {
        let remaining = chain_timeout.saturating_sub(chain_started.elapsed());
        if remaining.is_zero() {
            return ProviderAttempt::Terminal(WebExecution::simple_error(
                "WEB_TIMEOUT",
                "managed web search provider chain timed out",
            ));
        }
        search_provider(
            runtime,
            provider,
            query,
            max_results,
            backend,
            remaining,
            cancel,
        )
    }) {
        ProviderChain::Success {
            provider,
            value,
            tried,
        } => {
            write_json_record(
                &runtime.log,
                "WEB",
                json!({
                    "kind": "search_chain_result",
                    "timestamp": timestamp(),
                    "tool": "web_search",
                    "backend": backend.name(),
                    "provider_attempt_order": provider_attempt_order.as_slice(),
                    "providers_tried": tried.as_slice(),
                    "selected_provider": provider.name(),
                    "extraction_result_count": value.results.len(),
                    "outcome": "success",
                    "failure_stage": Value::Null,
                    "failure_reason": Value::Null,
                }),
            );
            WebExecution::success(json!({
                "ok": true,
                "query": query,
                "results": value.results,
                "backend": backend.name(),
                "provider": provider.name(),
                "providers_tried": tried,
                "requested_url": value.request_url,
                "final_url": value.final_url,
                "http_status": value.http_status,
                "content_type": value.content_type,
                "elapsed_ms": value.elapsed.as_millis() as u64,
            }))
        }
        ProviderChain::Exhausted { failures, tried } => {
            write_json_record(
                &runtime.log,
                "WEB",
                json!({
                    "kind": "search_chain_result",
                    "timestamp": timestamp(),
                    "tool": "web_search",
                    "backend": backend.name(),
                    "provider_attempt_order": provider_attempt_order.as_slice(),
                    "providers_tried": tried.as_slice(),
                    "selected_provider": Value::Null,
                    "extraction_result_count": 0,
                    "outcome": "failure",
                    "failure_stage": "provider_chain",
                    "failure_reason": "configured search provider chain exhausted",
                }),
            );
            WebExecution::error(
                "WEB_SEARCH_FAILED",
                json!({
                    "ok": false,
                    "error": {
                        "code": "WEB_SEARCH_FAILED",
                        "message": "configured search provider chain exhausted"
                    },
                    "providers_tried": tried,
                    "failures": failures.iter().map(ProviderFailure::as_json).collect::<Vec<_>>(),
                    "backend": backend.name(),
                }),
            )
        }
        ProviderChain::Terminal(error) => {
            write_json_record(
                &runtime.log,
                "WEB",
                json!({
                    "kind": "search_chain_result",
                    "timestamp": timestamp(),
                    "tool": "web_search",
                    "backend": backend.name(),
                    "provider_attempt_order": provider_attempt_order.as_slice(),
                    "providers_tried": Value::Null,
                    "selected_provider": Value::Null,
                    "extraction_result_count": Value::Null,
                    "outcome": "failure",
                    "failure_stage": "provider_chain",
                    "failure_reason": error.code,
                }),
            );
            error
        }
    }
}
