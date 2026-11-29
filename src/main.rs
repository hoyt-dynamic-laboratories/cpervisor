mod clock;
mod config;
mod display;
mod engine;
mod ehrso;
mod logging;
mod process_runner;
mod provider;
mod runner;
mod tool_definitions;
mod tools;
mod ui;

mod web;
mod web_limits;
mod revision;

use config::ProfileName;
use display::{sanitize_display, DisplayMode};
use engine::ExchangeOutcome;
use ehrso::Hrs;
use logging::*;
use runner::{CancellationRequester, Runner, RunnerConfig, RunnerEvent};
use std::env;
use std::fmt::Display;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::raw::c_int;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const DEFAULT_LOG_PATH: &str = "cpervisor.log";
const DEFAULT_RAW_LOG_PATH: &str = "cpervisor.raw.log";
pub(crate) use revision::HUMAN_REVISION;
const INTERRUPTED_EXIT: i32 = 130;
const CANCEL_POLL: Duration = Duration::from_millis(25);
const SIGINT: c_int = 2;
const SIG_ERR: usize = usize::MAX;
static UI_SIGNALS: AtomicBool = AtomicBool::new(false);
static SIGNAL_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn signal(signum: c_int, handler: usize) -> usize;
}

#[derive(Debug)]
struct Config {
    profile: ProfileName,
    log_path: String,
    config_path: Option<PathBuf>,
    prompt: String,
    ui: bool,
    rawlog: bool,
}

struct HeadlessDisplay {
    stdout: io::Stdout,
    reasoning_seen: bool,
    content_started: bool,
}

impl HeadlessDisplay {
    fn new() -> Self {
        Self {
            stdout: io::stdout(),
            reasoning_seen: false,
            content_started: false,
        }
    }

    fn handle(&mut self, event: &RunnerEvent, log: &SharedLog) {
        match event {
            RunnerEvent::Reasoning(text) => {
                let safe = sanitize_display(text, DisplayMode::Multiline);
                stdout_write(&mut self.stdout, log, safe.as_bytes());
                self.reasoning_seen = true;
            }
            RunnerEvent::Text(text) => {
                if !self.content_started && self.reasoning_seen {
                    stdout_write(&mut self.stdout, log, b"\n\n");
                }
                let safe = sanitize_display(text, DisplayMode::Multiline);
                stdout_write(&mut self.stdout, log, safe.as_bytes());
                self.content_started = true;
            }
            RunnerEvent::Telemetry(_) | RunnerEvent::Engine(_) | RunnerEvent::Finished { .. } => {}
        }
    }

    fn finish(&mut self, log: &SharedLog) {
        if self.reasoning_seen || self.content_started {
            stdout_write(&mut self.stdout, log, b"\n");
        }
    }
}

fn usage() -> String {
    format!(
        r#"cpervisor Rev.{HUMAN_REVISION}

Usage:
  cpervisor --profile <NAME> [OPTIONS]
  cpervisor --profile <NAME> [OPTIONS] "prompt"

Options:
  --profile NAME select an operator-defined profile from cpervisor.toml
  --log PATH     log file path
  --rawlog       additionally capture exact provider response-body bytes to cpervisor.raw.log
  --config PATH  startup configuration file (default: ./cpervisor.toml)
  --dump-tools   print compiled model-facing tool definitions as JSON and exit
  -h, --help     print help
  -V, --version  print version

A profile is required for every launch. With no prompt, cpervisor opens its primary-screen editor. F4 toggles bare terminal."#
    )
}

fn select_profile(selected: &mut Option<ProfileName>, profile: ProfileName) -> Result<(), String> {
    if let Some(existing) = selected.as_ref() {
        return Err(format!(
            "profile already selected as {}; choose exactly one profile",
            existing.as_str()
        ));
    }
    *selected = Some(profile);
    Ok(())
}

fn parse_args_from<I>(args: I) -> Result<Config, String>
where
    I: IntoIterator<Item = String>,
{
    let mut profile = None;
    let mut log_path = DEFAULT_LOG_PATH.to_string();
    let mut config_path = None;
    let mut prompt_parts = Vec::new();
    let mut rawlog = false;
    let mut positional_only = false;
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        if positional_only {
            prompt_parts.push(arg);
            continue;
        }

        match arg.as_str() {
            "--" => positional_only = true,
            "--profile" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                if value.starts_with("--") || value.is_empty() {
                    return Err(format!("{arg} requires a profile name"));
                }
                select_profile(&mut profile, ProfileName::new(value)?)?;
            }
            "--log" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--log requires a value".to_string())?;
                if value.starts_with("--") {
                    return Err("--log requires a value".to_string());
                }
                log_path = value;
            }
            "--rawlog" => rawlog = true,
            "--config" => {
                let value = args
                    .next()
                    .ok_or_else(|| "--config requires a value".to_string())?;
                if value.starts_with("--") || value.is_empty() {
                    return Err("--config requires a non-empty path".to_string());
                }
                config_path = Some(PathBuf::from(value));
            }
            _ if arg.starts_with('-') => return Err(format!("invalid argument: {arg}")),
            _ => prompt_parts.push(arg),
        }
    }

    if log_path.is_empty() {
        return Err("--log value must not be empty".to_string());
    }
    let profile = profile
        .ok_or_else(|| "a model profile is required; launch with --profile <NAME>".to_string())?;

    let ui = prompt_parts.is_empty();
    Ok(Config {
        profile,
        log_path,
        config_path,
        prompt: prompt_parts.join(" "),
        ui,
        rawlog,
    })
}

extern "C" fn sigint_handler(_: c_int) {
    SIGNAL_REQUESTED.store(true, Ordering::SeqCst);
    // Wake the UI's blocking terminal read through its resize listener.
    if UI_SIGNALS.load(Ordering::Relaxed) {
        unsafe { libc::kill(libc::getpid(), libc::SIGWINCH); }
    }
}

pub(crate) fn sigint_requested() -> bool {
    SIGNAL_REQUESTED.load(Ordering::SeqCst)
}

fn install_sigint_handler() -> Result<(), &'static str> {
    let previous = unsafe { signal(SIGINT, sigint_handler as *const () as usize) };
    if previous == SIG_ERR {
        Err("cannot install SIGINT handler")
    } else {
        Ok(())
    }
}

fn spawn_signal_bridge(
    requester: CancellationRequester,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || loop {
        thread::park_timeout(CANCEL_POLL);
        if SIGNAL_REQUESTED.load(Ordering::SeqCst) {
            requester.request("sigint");
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
    })
}

fn stdout_write(stdout: &mut impl Write, log: &SharedLog, bytes: &[u8]) {
    if let Err(error) = stdout.write_all(bytes) {
        fatal(log, "STDOUT_WRITE_FAILED", error);
    }
    if let Err(error) = stdout.flush() {
        fatal(log, "STDOUT_WRITE_FAILED", error);
    }
}

fn fatal(log: &SharedLog, code: &str, message: impl Display) -> ! {
    let message = message.to_string();
    let safe_code = sanitize_display(code, DisplayMode::SingleLine);
    let safe_message = sanitize_display(&message, DisplayMode::Multiline);
    eprintln!("{safe_code}: {safe_message}");
    write_app_error(log, code, &message);
    write_app_exit(log, "failed", Some(code));
    process::exit(1);
}

fn finish_process(log: &SharedLog, status: &str, detail: Option<&str>, exit_code: i32) -> ! {
    write_app_exit(log, status, detail);
    process::exit(exit_code);
}

fn tool_inventory_json() -> Result<String, String> {
    let definitions = tools::definitions();
    let model_facing = provider::llama_cpp::encode_tool_definitions(&definitions);
    serde_json::to_string_pretty(&serde_json::json!({
        "cpervisor_version": HUMAN_REVISION,
        "tools": model_facing,
    }))
    .map_err(|error| format!("cannot serialize tool inventory: {error}"))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() == 1 {
        match args[0].as_str() {
            "--help" | "-h" => {
                println!("{}", usage());
                return;
            }
            "--version" | "-V" => {
                println!("cpervisor Rev.{HUMAN_REVISION}");
                return;
            }
            "--dump-tools" => {
                match tool_inventory_json() {
                    Ok(inventory) => println!("{inventory}"),
                    Err(error) => {
                        eprintln!("TOOL_EXPORT_FAILED: {}", sanitize_display(&error, DisplayMode::Multiline));
                        process::exit(1);
                    }
                }
                return;
            }
            _ => {}
        }
    }

    let config = match parse_args_from(args) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("INPUT_FAILED: {}\n{}", sanitize_display(&error, DisplayMode::Multiline), usage());
            process::exit(1);
        }
    };

    let invocation_cwd = match env::current_dir() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("INPUT_FAILED: cannot determine invocation working directory: {}", sanitize_display(&error.to_string(), DisplayMode::SingleLine));
            process::exit(1);
        }
    };

    let selected_config = config.config_path.as_deref();
    let startup =
        match config::load_startup_config(&invocation_cwd, selected_config, config.profile.clone())
        {
            Ok(startup) => startup,
            Err(error) => {
                eprintln!("{}: {}", sanitize_display(error.code, DisplayMode::SingleLine), sanitize_display(&error.message, DisplayMode::Multiline));
                process::exit(1);
            }
        };

    let file = match OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config.log_path)
    {
        Ok(file) => file,
        Err(error) => log_failure_exit(format!("cannot open {}: {error}", config.log_path)),
    };
    let log = SharedLog::new(file);
    let raw_log = if config.rawlog {
        let raw_file = match OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(DEFAULT_RAW_LOG_PATH)
        {
            Ok(file) => file,
            Err(error) => log_failure_exit(format!("cannot open {DEFAULT_RAW_LOG_PATH}: {error}")),
        };
        let empty = match raw_file.metadata() {
            Ok(meta) => meta.len() == 0,
            Err(error) => {
                log_failure_exit(format!("cannot inspect {DEFAULT_RAW_LOG_PATH}: {error}"))
            }
        };
        Some(SharedRawLog::new(raw_file, empty))
    } else {
        None
    };
    write_app_start(&log, HUMAN_REVISION);

    let hrs_file = match ehrso::open_locked_hrs(std::path::Path::new("hrs.json")) {
        Ok(file) => file,
        Err(error) => fatal(&log, error.code(), error),
    };
    let hrs = Hrs::new(hrs_file)
        .unwrap_or_else(|error| fatal(&log, "HRS_INIT_FAILED", format!("cannot initialize hrs.json: {error}")));

    let context_info = provider::llama_cpp::LlamaCpp {
        endpoint: startup.profile.endpoint.clone(),
        model: startup.profile.model.clone(),
    }
    .context_info();
    write_json_record(
        &log,
        "CONTEXT",
        serde_json::json!({
            "profile": startup.profile.name.as_str(),
            "model": startup.profile.model.as_str(),
            "trained_context": context_info.trained_context,
            "effective_context": context_info.effective_context,
            "source": "llama_adapter",
        }),
    );
    if !config.ui {
        eprintln!("profile: {}", sanitize_display(startup.profile.name.as_str(), DisplayMode::SingleLine));
        eprintln!("model: {}", sanitize_display(&startup.profile.model, DisplayMode::SingleLine));
        eprintln!(
            "context: {}",
            context_info
                .effective_context
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        );
    }
    let tool_runtime = tools::ToolRuntime::new(
        invocation_cwd.clone(),
        startup.web_enabled,
        startup.web_search_providers.clone(),
        log.clone(),
    );

    UI_SIGNALS.store(config.ui, Ordering::Relaxed);
    if let Err(error) = install_sigint_handler() {
        fatal(&log, "CANCEL_SETUP_FAILED", error);
    }


    if config.ui {
        let ui_config = ui::UiConfig {
            cockpit: startup.cockpit,
            profile: startup.profile.clone(),
            context_info,
            tool_runtime: Arc::clone(&tool_runtime),
            instructions: Arc::clone(&startup.instructions),
            hrs: hrs.clone(),
        };
        match ui::run(ui_config, log.clone(), raw_log.clone()) {
            Ok(ui::UiExit::Normal) => finish_process(&log, "normal", None, 0),
            Ok(ui::UiExit::SigInt) => {
                finish_process(&log, "interrupted", Some("sigint"), INTERRUPTED_EXIT)
            }
            Err(error) => fatal(&log, "UI_FAILED", error),
        }
    }

    let mut runner = Runner::new(
        RunnerConfig {
            profile: startup.profile,
            context_info,
            tool_runtime,
            instructions: startup.instructions,
            hrs: hrs.clone(),
        },
        log.clone(),
        raw_log,
    );
    if let Err(error) = runner.start(config.prompt) {
        fatal(&log, error.code, error.message);
    }

    let cancel_requester = runner
        .cancellation_requester()
        .expect("active turn must expose cancellation requester");
    let bridge_stop = Arc::new(AtomicBool::new(false));
    let bridge = spawn_signal_bridge(cancel_requester, Arc::clone(&bridge_stop));
    let mut display = HeadlessDisplay::new();
    let mut final_outcome = None;

    while runner.is_busy() {
        for event in runner.poll() {
            display.handle(&event, &log);
            if let RunnerEvent::Finished { outcome } = event {
                final_outcome = Some(outcome);
            }
        }
        if runner.is_busy() {
            thread::park_timeout(CANCEL_POLL);
        }
    }

    bridge_stop.store(true, Ordering::SeqCst);
    bridge.thread().unpark();
    if bridge.join().is_err() {
        fatal(
            &log,
            "CANCEL_WORKER_FAILED",
            "signal bridge thread panicked",
        );
    }
    display.finish(&log);

    let outcome = final_outcome.unwrap_or_else(|| {
        ExchangeOutcome::Failed(provider::Error::new(
            "RUNNER_OUTCOME_MISSING",
            "runner settled without exposing the final turn outcome",
        ))
    });
    match outcome {
        ExchangeOutcome::Completed => {
            let app_status = if SIGNAL_REQUESTED.load(Ordering::SeqCst) {
                "interrupted"
            } else {
                "normal"
            };
            let detail = (app_status == "interrupted").then_some("sigint_after_turn_completion");
            let exit_code = if app_status == "interrupted" {
                INTERRUPTED_EXIT
            } else {
                0
            };
            finish_process(&log, app_status, detail, exit_code)
        }
        ExchangeOutcome::Cancelled => {
            eprintln!("INTERRUPTED: cancellation requested");
            finish_process(
                &log,
                "interrupted",
                Some("turn_cancelled"),
                INTERRUPTED_EXIT,
            )
        }
        ExchangeOutcome::Failed(error) => {
            eprintln!(
                "{}: {}",
                sanitize_display(error.code, DisplayMode::SingleLine),
                sanitize_display(&error.message, DisplayMode::Multiline)
            );
            finish_process(&log, "failed", Some(error.code), 1)
        }
    }
}
