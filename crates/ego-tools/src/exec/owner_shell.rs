//! Owner-terminal execution. This is not a tool or a process-policy adapter.

use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use ego_core::turn::CancelToken;
use tokio::io::AsyncReadExt;

use super::editor_process::ForegroundTerminal;
use super::process_tree::ManagedChild;

const GRACE: Duration = Duration::from_millis(500);

/// The caller must own the terminal, outside the editor's raw-mode read.
/// Streams are forwarded without a preview limit; the callback owns capture.
/// No permission, environment filtering, hook, or sandbox policy is consulted.
pub fn run_owner_shell(
    source: &str,
    cwd: &Path,
    cancel: &CancelToken,
    mut output: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<ExitStatus> {
    super::runtime_handle().block_on(async {
        if cancel.is_cancelled() {
            return Err(io::Error::other("owner shell cancelled before launch"));
        }
        let mut command = if cfg!(windows) {
            let mut command = tokio::process::Command::new("cmd.exe");
            command.args(["/C", source]);
            command
        } else {
            let mut command = tokio::process::Command::new("/bin/sh");
            command.args(["-c", source]);
            command
        };
        command.current_dir(cwd).stdin(Stdio::inherit())
            .stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = ManagedChild::spawn(command)?;
        let mut terminal = match ForegroundTerminal::acquire(child.tree_id()) {
            Ok(terminal) => terminal,
            Err(error) => {
                let cleaned = child.terminate(GRACE).await;
                return Err(io::Error::other(format!(
                    "owner shell terminal handoff failed: {error}; process cleanup confirmed: {cleaned}"
                )));
            }
        };
        let mut stdout = child.take_stdout().expect("piped stdout");
        let mut stderr = child.take_stderr().expect("piped stderr");
        let mut out = [0; 8192];
        let mut err = [0; 8192];
        let mut out_open = true;
        let mut err_open = true;
        let mut status = None;
        let mut cleaned = false;
        let mut drain_deadline = None;
        let mut resumed_handoff = false;
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let settled: io::Result<()> = async {
            while status.is_none() || out_open || err_open {
                tokio::select! {
                    result = stdout.read(&mut out), if out_open => {
                        let size = result?;
                        out_open = size != 0;
                        if out_open { output(&out[..size])?; }
                    }
                    result = stderr.read(&mut err), if err_open => {
                        let size = result?;
                        err_open = size != 0;
                        if err_open { output(&err[..size])?; }
                    }
                    _ = tick.tick() => {
                        if cancel.is_cancelled() {
                            return Err(io::Error::other("owner shell cancelled"));
                        }
                        if drain_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                            return Err(io::Error::other("owner shell exited but an output pipe remains open; output capture is incomplete"));
                        }
                        if status.is_none() {
                            check_stopped(child.tree_id(), &mut resumed_handoff)?;
                        }
                        if status.is_none() && let Some(exit) = child.try_wait()? {
                            status = Some(exit);
                            cleaned = child.cleanup_after_exit(GRACE).await;
                            drain_deadline = Some(tokio::time::Instant::now() + GRACE);
                            if !cleaned {
                                return Err(io::Error::other("owner shell process-tree cleanup is uncertain"));
                            }
                        }
                    }
                }
            }
            Ok(())
        }.await;
        if !cleaned {
            cleaned = child.terminate(GRACE).await;
        }
        let restored = terminal.restore();
        if !cleaned {
            return Err(io::Error::other(format!(
                "owner shell process-tree cleanup is uncertain; settlement: {settled:?}; terminal restore: {restored:?}"
            )));
        }
        restored?;
        settled?;
        Ok(status.expect("settled shell status"))
    })
}

#[cfg(unix)]
fn check_stopped(tree_id: Option<u32>, resumed_handoff: &mut bool) -> io::Result<()> {
    use nix::sys::signal::{Signal, killpg};
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

    let pid = tree_id
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::other("owner shell has no process group"))?;
    // Observe stop events only: Tokio retains exclusive ownership of exit status.
    let stopped = match waitid(
        WaitId::Pid(pid),
        WaitIdOptions::STOPPED | WaitIdOptions::NOHANG,
    ) {
        Ok(status) => status,
        Err(rustix::io::Errno::CHILD) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let Some(signal) = stopped.and_then(|status| status.stopping_signal()) else {
        return Ok(());
    };
    let group = nix::unistd::Pid::from_raw(pid.as_raw_pid());
    // A child can read stdin between spawn and tcsetpgrp. Resume that one
    // handoff race only after verifying that it now owns the terminal.
    if signal == Signal::SIGTTIN as i32
        && !*resumed_handoff
        && nix::unistd::tcgetpgrp(std::io::stdin()).map_err(io::Error::from)? == group
    {
        *resumed_handoff = true;
        return killpg(group, Signal::SIGCONT).map_err(io::Error::from);
    }
    Err(io::Error::other(format!(
        "owner shell stopped by signal {signal}; stopped jobs are not retained"
    )))
}

#[cfg(not(unix))]
fn check_stopped(_tree_id: Option<u32>, _resumed_handoff: &mut bool) -> io::Result<()> {
    Ok(())
}
