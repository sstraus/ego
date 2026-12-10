//! Protocol-neutral execution for a secret-bearing child exchange.

use std::ffi::OsString;
use std::fmt;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use ego_core::credentials::SecretMaterial;
use ego_core::permit::shell::redact_credentials;
use ego_core::permit::{CanonPath, terminal_safe};
use ego_core::secrets::SecretValues;
use ego_core::turn::CancelToken;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::task::JoinHandle;
use zeroize::{Zeroize as _, Zeroizing};

use super::process_tree::ManagedChild;

/// Complete authority and lifecycle bounds for one secret child exchange.
pub struct SecretChildRequest {
    pub argv: Vec<OsString>,
    pub cwd: Option<CanonPath>,
    pub stdin: Option<SecretMaterial>,
    pub cancel: CancelToken,
    pub run_deadline: Option<Instant>,
    pub command_timeout: Duration,
    pub termination_grace: Duration,
}

/// Successful, opaque credential-protocol output.
pub struct SecretChildOutput {
    stdout: SecretMaterial,
}

impl SecretChildOutput {
    pub fn stdout(&self) -> &SecretMaterial {
        &self.stdout
    }

    pub fn into_stdout(self) -> SecretMaterial {
        self.stdout
    }
}

impl fmt::Debug for SecretChildOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretChildOutput")
            .field("stdout", &self.stdout)
            .finish()
    }
}

/// Closed failure classification for a child exchange. Any text it carries
/// has known secrets masked.
#[derive(Debug)]
pub enum SecretChildError {
    InvalidRequest(&'static str),
    ProtocolFraming,
    ProtocolEarlyEof,
    ProtocolOutputLimit,
    Launch(std::io::Error),
    Io(std::io::Error),
    Cancelled,
    RunTimeout,
    CommandTimeout,
    /// `stderr` is bounded, terminal-safe and has every known secret masked.
    Exit {
        code: Option<i32>,
        stderr: String,
    },
    CleanupUncertain {
        cause: Option<Box<SecretChildError>>,
    },
}

impl fmt::Display for SecretChildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(reason) => formatter.write_str(reason),
            Self::ProtocolFraming => formatter.write_str("invalid protocol child frame"),
            Self::ProtocolEarlyEof => {
                formatter.write_str("protocol child stdout ended before the frame")
            }
            Self::ProtocolOutputLimit => {
                formatter.write_str("protocol child stdout frame exceeds limits")
            }
            Self::Launch(error) => write!(formatter, "could not start credential command: {error}"),
            Self::Io(error) => write!(formatter, "credential command I/O failed: {error}"),
            Self::Cancelled => formatter.write_str("credential command was cancelled"),
            Self::RunTimeout => formatter.write_str("run deadline expired"),
            Self::CommandTimeout => formatter.write_str("credential command timed out"),
            Self::Exit { code, stderr } => {
                match code {
                    Some(code) => write!(formatter, "credential command exited with code {code}")?,
                    None => formatter.write_str("credential command exited by signal")?,
                }
                if !stderr.is_empty() {
                    write!(formatter, ": {stderr}")?;
                }
                Ok(())
            }
            Self::CleanupUncertain { cause } => {
                formatter.write_str("credential command process-tree cleanup is uncertain")?;
                if let Some(cause) = cause {
                    write!(formatter, " after {cause}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for SecretChildError {}

enum Settlement {
    Exited(ExitStatus),
    Failed(SecretChildError),
}

/// Run one secret-bearing process while retaining and cleaning its whole tree.
pub async fn run_secret_child(
    request: SecretChildRequest,
) -> Result<SecretChildOutput, SecretChildError> {
    let program = validate_secret_request(&request)?;

    let mut command = tokio::process::Command::new(program);
    command
        .args(&request.argv[1..])
        .stdin(if request.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd.as_path());
    }
    let mut child = ManagedChild::spawn(command).map_err(SecretChildError::Launch)?;
    let Some(stdout) = child.take_stdout() else {
        child.terminate(request.termination_grace).await;
        return Err(SecretChildError::InvalidRequest(
            "credential command stdout pipe was not installed",
        ));
    };
    let mut stdout_task = Some(tokio::spawn(read_secret(stdout)));
    let mut known_secrets = request
        .stdin
        .as_ref()
        .map(request_secrets)
        .unwrap_or_default();
    let mut stdin_task = match (request.stdin, child.take_stdin()) {
        (Some(secret), Some(stdin)) => Some(tokio::spawn(write_secret(stdin, secret))),
        (Some(_), None) => {
            child.terminate(request.termination_grace).await;
            let _ = finish_stdout(stdout_task.take()).await;
            return Err(SecretChildError::InvalidRequest(
                "credential command stdin pipe was not installed",
            ));
        }
        (None, _) => None,
    };
    let mut stderr_task = child
        .take_stderr()
        .map(|stderr| tokio::spawn(read_stderr(stderr)));

    let mut stdout_result = None;
    let settlement = wait_secret_child(
        &mut child,
        &request.cancel,
        request.run_deadline,
        request.command_timeout,
        &mut stdin_task,
        &mut stdout_task,
        &mut stdout_result,
    )
    .await;

    let (status, cleanup_complete) = match settlement {
        Settlement::Exited(status) => (
            Some(status),
            child.cleanup_after_exit(request.termination_grace).await,
        ),
        Settlement::Failed(error) => {
            abort_stderr(stderr_task.take());
            let cleanup = child.terminate(request.termination_grace).await;
            let _ = finish_stdin(stdin_task.take()).await;
            let _ = finish_stdout(stdout_task.take()).await;
            return if cleanup {
                Err(error)
            } else {
                Err(SecretChildError::CleanupUncertain {
                    cause: Some(Box::new(error)),
                })
            };
        }
    };

    let failure_stderr = if status.as_ref().is_some_and(ExitStatus::success) {
        abort_stderr(stderr_task.take());
        None
    } else {
        Some(finish_stderr(stderr_task.take(), request.termination_grace).await)
    };
    let stdin_result = finish_stdin(stdin_task.take()).await;
    let pending_stdout = if stdin_result.is_err() {
        // Preserve the input error and avoid an unbounded wait for an inherited stdout pipe.
        if let Some(task) = stdout_task.take() {
            task.abort();
        }
        None
    } else if stdout_result.is_none() {
        Some(finish_stdout(stdout_task.take()).await)
    } else {
        None
    };
    if !cleanup_complete {
        return Err(SecretChildError::CleanupUncertain {
            cause: match status.as_ref() {
                Some(status) if status.success() => None,
                Some(status) => Some(Box::new(SecretChildError::Exit {
                    code: status.code(),
                    stderr: String::new(),
                })),
                None => None,
            },
        });
    }
    stdin_result?;
    if let Some(output) = pending_stdout {
        stdout_result = Some(output?);
    }
    let status = status.expect("an exited settlement has a status");
    if !status.success() {
        if let Some(stdout) = &stdout_result {
            known_secrets.extend(request_secrets(stdout));
        }
        return Err(SecretChildError::Exit {
            code: status.code(),
            stderr: masked_diagnostic(failure_stderr.unwrap_or_default(), known_secrets),
        });
    }
    Ok(SecretChildOutput {
        stdout: stdout_result.expect("stdout reaches EOF after child exit"),
    })
}

fn validate_secret_request(request: &SecretChildRequest) -> Result<&OsString, SecretChildError> {
    if request.cancel.is_cancelled() {
        return Err(SecretChildError::Cancelled);
    }
    if request
        .run_deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(SecretChildError::RunTimeout);
    }
    if request.command_timeout.is_zero() {
        return Err(SecretChildError::InvalidRequest(
            "credential command timeout must be greater than zero",
        ));
    }
    if request.termination_grace.is_zero() {
        return Err(SecretChildError::InvalidRequest(
            "credential command termination grace must be greater than zero",
        ));
    }
    let Some(program) = request.argv.first() else {
        return Err(SecretChildError::InvalidRequest(
            "credential command argv must not be empty",
        ));
    };

    Ok(program)
}

async fn wait_secret_child(
    child: &mut ManagedChild,
    cancel: &CancelToken,
    run_deadline: Option<Instant>,
    command_timeout: Duration,
    stdin_task: &mut Option<JoinHandle<std::io::Result<()>>>,
    stdout_task: &mut Option<JoinHandle<std::io::Result<SecretMaterial>>>,
    stdout_result: &mut Option<SecretMaterial>,
) -> Settlement {
    let started = Instant::now();
    loop {
        if cancel.is_cancelled() {
            break Settlement::Failed(SecretChildError::Cancelled);
        }
        if run_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break Settlement::Failed(SecretChildError::RunTimeout);
        }
        if started.elapsed() >= command_timeout {
            break Settlement::Failed(SecretChildError::CommandTimeout);
        }
        match child.try_wait() {
            Ok(Some(status)) => break Settlement::Exited(status),
            Ok(None) => {}
            Err(error) => break Settlement::Failed(SecretChildError::Io(error)),
        }
        if stdin_task.as_ref().is_some_and(JoinHandle::is_finished) {
            let task = stdin_task.take().expect("finished stdin task is present");
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => break Settlement::Failed(SecretChildError::Io(error)),
                Err(error) => {
                    break Settlement::Failed(SecretChildError::Io(std::io::Error::other(error)));
                }
            }
        }
        if stdout_task.as_ref().is_some_and(JoinHandle::is_finished) {
            let task = stdout_task.take().expect("finished stdout task is present");
            match task.await {
                Ok(Ok(stdout)) => *stdout_result = Some(stdout),
                Ok(Err(error)) => break Settlement::Failed(SecretChildError::Io(error)),
                Err(error) => {
                    break Settlement::Failed(SecretChildError::Io(std::io::Error::other(error)));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Largest stderr prefix kept for a failure diagnostic.
const STDERR_CAPTURE_BYTES: usize = 8192;
/// Largest diagnostic shown to the owner after masking.
const DIAGNOSTIC_BYTES: usize = 4096;

/// Shortest JSON field value treated as a secret when masking a diagnostic.
const MIN_FIELD_SECRET_BYTES: usize = 6;

#[derive(Default)]
struct CapturedStderr {
    bytes: Vec<u8>,
    truncated: bool,
}

/// Keep a bounded prefix and drain the rest so the child never blocks on a full pipe.
async fn read_stderr(mut stderr: tokio::process::ChildStderr) -> CapturedStderr {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut chunk = [0_u8; 1024];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let room = STDERR_CAPTURE_BYTES - bytes.len();
                bytes.extend_from_slice(&chunk[..count.min(room)]);
                truncated |= count > room;
            }
        }
    }
    CapturedStderr { bytes, truncated }
}

fn abort_stderr(task: Option<JoinHandle<CapturedStderr>>) {
    if let Some(task) = task {
        task.abort();
    }
}

/// A descendant holding the pipe open must not delay the failure report.
async fn finish_stderr(
    task: Option<JoinHandle<CapturedStderr>>,
    grace: Duration,
) -> CapturedStderr {
    let Some(mut task) = task else {
        return CapturedStderr::default();
    };
    match tokio::time::timeout(grace, &mut task).await {
        Ok(Ok(captured)) => captured,
        _ => {
            task.abort();
            CapturedStderr::default()
        }
    }
}

/// The request or reply bytes plus every JSON string inside them, so a helper
/// that echoes one field of a credential blob is still masked.
fn request_secrets(material: &SecretMaterial) -> Vec<Vec<u8>> {
    let bytes = material.expose_secret_bytes();
    let mut values = vec![bytes.trim_ascii().to_vec()];
    if let Ok(json) = serde_json::from_slice::<serde_json::Value>(bytes) {
        collect_strings(&json, &mut values);
    }
    values
}

fn collect_strings(value: &serde_json::Value, out: &mut Vec<Vec<u8>>) {
    match value {
        // Short words would mask ordinary diagnostic text.
        serde_json::Value::String(text) if text.len() >= MIN_FIELD_SECRET_BYTES => {
            out.push(text.as_bytes().to_vec());
        }
        serde_json::Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        serde_json::Value::Object(items) => {
            items.values().for_each(|item| collect_strings(item, out));
        }
        _ => {}
    }
}

/// Exact known secrets first, then credential shapes, then terminal escapes.
/// A capture cut by the byte limit drops its last word, which could be the
/// start of a secret that the exact match can no longer recognise.
fn masked_diagnostic(captured: CapturedStderr, secrets: Vec<Vec<u8>>) -> String {
    let mut text = String::from_utf8_lossy(&captured.bytes).into_owned();
    if captured.truncated {
        let kept = text.rfind(char::is_whitespace).unwrap_or(0);
        text.truncate(kept);
    }
    let masked = SecretValues::new(secrets).mask(&text);
    let mut shown = terminal_safe(&redact_credentials(&masked));
    if shown.len() > DIAGNOSTIC_BYTES {
        let end = ego_core::text_bound::prefix(&shown, DIAGNOSTIC_BYTES - '…'.len_utf8());
        shown.truncate(end);
        shown.push('…');
    }
    shown
}

async fn write_secret(
    mut stdin: tokio::process::ChildStdin,
    secret: SecretMaterial,
) -> std::io::Result<()> {
    stdin.write_all(secret.expose_secret_bytes()).await?;
    stdin.shutdown().await
}

async fn read_secret(mut stdout: tokio::process::ChildStdout) -> std::io::Result<SecretMaterial> {
    let mut bytes = Zeroizing::new(Vec::new());
    if let Err(error) = stdout.read_to_end(&mut bytes).await {
        bytes.zeroize();
        return Err(error);
    }
    Ok(SecretMaterial::new(std::mem::take(&mut *bytes)))
}

async fn finish_stdin(
    task: Option<JoinHandle<std::io::Result<()>>>,
) -> Result<(), SecretChildError> {
    let Some(task) = task else {
        return Ok(());
    };
    join_pipe(task).await
}

async fn finish_stdout(
    task: Option<JoinHandle<std::io::Result<SecretMaterial>>>,
) -> Result<SecretMaterial, SecretChildError> {
    let Some(task) = task else {
        return Err(SecretChildError::InvalidRequest(
            "credential command stdout task was absent",
        ));
    };
    join_pipe(task).await
}

async fn join_pipe<T>(task: JoinHandle<std::io::Result<T>>) -> Result<T, SecretChildError> {
    task.await
        .map_err(|error| SecretChildError::Io(std::io::Error::other(error)))?
        .map_err(SecretChildError::Io)
}
