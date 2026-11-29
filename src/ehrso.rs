use crate::logging::log_failure_exit;
use serde_json::json;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex};

struct State {
    file: File,
    first: bool,
}

#[derive(Debug)]
pub(crate) enum HrsOpenError {
    Unsafe(String),
    Busy,
    Io(String),
}

impl HrsOpenError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Unsafe(_) => "HRS_UNSAFE_FILE",
            Self::Busy => "HRS_BUSY",
            Self::Io(_) => "HRS_OPEN_FAILED",
        }
    }
}

impl fmt::Display for HrsOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsafe(message) | Self::Io(message) => f.write_str(message),
            Self::Busy => f.write_str("HRS is already in use by another cpervisor process."),
        }
    }
}

pub(crate) fn open_locked_hrs(path: &Path) -> Result<File, HrsOpenError> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            if matches!(error.raw_os_error(), Some(libc::ELOOP) | Some(libc::EISDIR)) {
                HrsOpenError::Unsafe(format!(
                    "unsafe HRS file {}: final path must be a regular non-symlink file",
                    path.display()
                ))
            } else {
                HrsOpenError::Io(format!("cannot open {}: {error}", path.display()))
            }
        })?;

    let metadata = file.metadata().map_err(|error| {
        HrsOpenError::Io(format!("cannot inspect {}: {error}", path.display()))
    })?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(HrsOpenError::Unsafe(format!(
            "unsafe HRS file {}: require a regular file with exactly one hard link",
            path.display()
        )));
    }

    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(HrsOpenError::Busy);
        }
        return Err(HrsOpenError::Io(format!(
            "cannot lock {}: {error}",
            path.display()
        )));
    }

    Ok(file)
}

#[derive(Clone)]
pub(crate) struct Hrs(Arc<Mutex<State>>);

impl Hrs {
    pub(crate) fn new(mut file: File) -> io::Result<Self> {
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"{\"records\":[]}")?;
        file.flush()?;
        Ok(Self(Arc::new(Mutex::new(State { file, first: true }))))
    }

    pub(crate) fn read_current(&self) -> String {
        let mut state = self.0.lock().unwrap_or_else(|_| log_failure_exit("HRS mutex poisoned"));
        state.file.flush().unwrap_or_else(|e| log_failure_exit(e));
        state.file.seek(SeekFrom::Start(0)).unwrap_or_else(|e| log_failure_exit(e));
        let mut contents = String::new();
        state.file.read_to_string(&mut contents).unwrap_or_else(|e| log_failure_exit(e));
        contents
    }

    pub(crate) fn append(&self, record_type: &str, text: &str) {
        let mut state = self.0.lock().unwrap_or_else(|_| log_failure_exit("HRS mutex poisoned"));
        state.file.seek(SeekFrom::End(-2)).unwrap_or_else(|e| log_failure_exit(e));
        let mut append = Vec::with_capacity(text.len().saturating_add(40));
        if !state.first {
            append.push(b',');
        }
        serde_json::to_writer(&mut append, &json!({"type": record_type, "text": text}))
            .unwrap_or_else(|e| log_failure_exit(e));
        append.extend_from_slice(b"]}");
        state.file.write_all(&append).unwrap_or_else(|e| log_failure_exit(e));
        state.file.flush().unwrap_or_else(|e| log_failure_exit(e));
        state.first = false;
    }
}
