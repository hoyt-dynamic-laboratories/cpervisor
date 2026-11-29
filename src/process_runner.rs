//! Shared bounded native-process execution for model-facing tools.
use crate::provider::CancellationToken;
use libc::{self, c_int};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(25);
const TERM_GRACE: Duration = Duration::from_millis(300);

pub(crate) enum StdoutSpec {
    Capture {
        limit: usize,
        terminate_on_limit: bool,
    },
    File(File),
}

pub(crate) struct ProcessSpec {
    pub(crate) executable: OsString,
    pub(crate) args: Vec<OsString>,
    pub(crate) cwd: PathBuf,
    pub(crate) stdin_bytes: Option<Vec<u8>>,
    pub(crate) stdout: StdoutSpec,
    pub(crate) stderr_limit: usize,
    pub(crate) timeout: Duration,
}

#[derive(Debug)]
pub(crate) struct CapturedOutput {
    pub(crate) bytes: Vec<u8>,
    pub(crate) total_bytes: u64,
    pub(crate) truncated: bool,
    pub(crate) read_error: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ProcessOutput {
    pub(crate) stdout: Option<CapturedOutput>,
    pub(crate) stderr: CapturedOutput,
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) timed_out: bool,
    pub(crate) cancelled: bool,
    pub(crate) stdout_limit_exceeded: bool,
    pub(crate) process_group_cleaned: bool,
    pub(crate) stdin_error: Option<String>,
}

#[derive(Debug)]
pub(crate) struct ProcessSpawnError {
    pub(crate) executable: OsString,
    pub(crate) error: io::Error,
}

fn drain_pipe<R: Read>(
    mut reader: R,
    cap: usize,
    terminate_on_limit: bool,
    limit_hit: Option<Arc<AtomicBool>>,
) -> CapturedOutput {
    let mut kept = Vec::with_capacity(cap.min(8192));
    let mut total = 0u64;
    let mut truncated = false;
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                return CapturedOutput {
                    bytes: kept,
                    total_bytes: total,
                    truncated,
                    read_error: None,
                };
            }
            Ok(count) => {
                total = total.saturating_add(count as u64);
                let room = cap.saturating_sub(kept.len());
                let keep = room.min(count);
                kept.extend_from_slice(&buffer[..keep]);
                if keep < count {
                    truncated = true;
                    if terminate_on_limit {
                        if let Some(flag) = &limit_hit {
                            flag.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
            Err(error) => {
                return CapturedOutput {
                    bytes: kept,
                    total_bytes: total,
                    truncated,
                    read_error: Some(error.to_string()),
                };
            }
        }
    }
}

fn group_signal(pgid: i32, signal: c_int) -> io::Result<()> {
    let rc = unsafe { libc::kill(-pgid, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn group_exists(pgid: i32) -> bool {
    match group_signal(pgid, 0) {
        Ok(()) => true,
        Err(error) => error.raw_os_error() == Some(libc::EPERM),
    }
}

fn terminate_group(pgid: i32) -> bool {
    if !group_exists(pgid) {
        return true;
    }
    let _ = group_signal(pgid, libc::SIGTERM);
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        if !group_exists(pgid) {
            return true;
        }
        thread::sleep(POLL_INTERVAL);
    }
    let _ = group_signal(pgid, libc::SIGKILL);
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        if !group_exists(pgid) {
            return true;
        }
        thread::sleep(POLL_INTERVAL);
    }
    !group_exists(pgid)
}

fn status_fields(status: ExitStatus) -> (Option<i32>, Option<i32>) {
    use std::os::unix::process::ExitStatusExt;
    (status.code(), status.signal())
}

pub(crate) fn run_process(
    spec: ProcessSpec,
    cancel: &CancellationToken,
) -> Result<ProcessOutput, ProcessSpawnError> {
    let limit_hit = Arc::new(AtomicBool::new(false));
    let (stdout_capture_config, stdout_stdio) = match spec.stdout {
        StdoutSpec::Capture {
            limit,
            terminate_on_limit,
        } => (Some((limit, terminate_on_limit)), Stdio::piped()),
        StdoutSpec::File(file) => (None, Stdio::from(file)),
    };
    let stdout_is_capture = stdout_capture_config.is_some();

    let mut command = Command::new(&spec.executable);
    command
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(if spec.stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(stdout_stdio)
        .stderr(Stdio::piped())
        .process_group(0);

    if cancel.is_cancelled() {
        return Ok(ProcessOutput {
            stdout: stdout_is_capture.then(|| CapturedOutput {
                bytes: Vec::new(),
                total_bytes: 0,
                truncated: false,
                read_error: None,
            }),
            stderr: CapturedOutput {
                bytes: Vec::new(),
                total_bytes: 0,
                truncated: false,
                read_error: None,
            },
            exit_code: None,
            signal: None,
            timed_out: false,
            cancelled: true,
            stdout_limit_exceeded: false,
            process_group_cleaned: true,
            stdin_error: None,
        });
    }

    let mut child = command.spawn().map_err(|error| ProcessSpawnError {
        executable: spec.executable.clone(),
        error,
    })?;
    let pgid = child.id() as i32;

    let stdout_thread = match stdout_capture_config {
        Some((limit, terminate_on_limit)) => {
            let stdout = child.stdout.take().expect("piped stdout missing");
            let flag = Arc::clone(&limit_hit);
            Some(thread::spawn(move || {
                drain_pipe(stdout, limit, terminate_on_limit, Some(flag))
            }))
        }
        None => None,
    };
    let stderr = child.stderr.take().expect("piped stderr missing");
    let stderr_limit = spec.stderr_limit;
    let stderr_thread = thread::spawn(move || drain_pipe(stderr, stderr_limit, false, None));

    let stdin_thread = match spec.stdin_bytes {
        Some(bytes) => {
            let mut stdin = child.stdin.take().expect("piped stdin missing");
            Some(thread::spawn(move || -> Result<(), String> {
                stdin
                    .write_all(&bytes)
                    .and_then(|_| stdin.flush())
                    .map_err(|error| error.to_string())
            }))
        }
        None => None,
    };

    let started = Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let mut limited = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = terminate_group(pgid);
                break Some(status);
            }
            Ok(None) => {}
            Err(_) => {
                let _ = terminate_group(pgid);
                break child.wait().ok();
            }
        }
        if cancel.is_cancelled() {
            cancelled = true;
            let _ = terminate_group(pgid);
            break child.wait().ok();
        }
        if limit_hit.load(Ordering::SeqCst) {
            limited = true;
            let _ = terminate_group(pgid);
            break child.wait().ok();
        }
        if started.elapsed() >= spec.timeout {
            timed_out = true;
            let _ = terminate_group(pgid);
            break child.wait().ok();
        }
        thread::sleep(POLL_INTERVAL);
    };

    let group_cleaned = terminate_group(pgid);
    let stdin_error = match stdin_thread {
        Some(handle) => match handle.join() {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some("stdin writer thread panicked".to_string()),
        },
        None => None,
    };
    let stdout = match stdout_thread {
        Some(handle) => match handle.join() {
            Ok(capture) => Some(capture),
            Err(_) => Some(CapturedOutput {
                bytes: Vec::new(),
                total_bytes: 0,
                truncated: false,
                read_error: Some("stdout capture thread panicked".to_string()),
            }),
        },
        None => None,
    };
    let stderr = match stderr_thread.join() {
        Ok(capture) => capture,
        Err(_) => CapturedOutput {
            bytes: Vec::new(),
            total_bytes: 0,
            truncated: false,
            read_error: Some("stderr capture thread panicked".to_string()),
        },
    };
    let (exit_code, signal) = status.map(status_fields).unwrap_or((None, None));

    Ok(ProcessOutput {
        stdout,
        stderr,
        exit_code,
        signal,
        timed_out,
        cancelled,
        stdout_limit_exceeded: limited || limit_hit.load(Ordering::SeqCst),
        process_group_cleaned: group_cleaned,
        stdin_error,
    })
}
