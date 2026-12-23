//! The native terminal owner is the only shell execution ingress.

use super::*;

// Bound model context, never the bytes written to the owner's terminal.
const CONTEXT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellReceipt {
    command: String,
    output: String,
    status: String,
    ok: bool,
}

impl ShellReceipt {
    pub(crate) fn context(&self) -> String {
        // Masking runs on this text before history encodes it as JSON data.
        format!(
            "Command: {}\nStatus: {}\nOutput:\n{}",
            self.command, self.status, self.output
        )
    }

    pub(crate) fn ok(&self) -> bool {
        self.ok
    }
}

pub(super) fn run(
    editor: &mut Reedline,
    status: &SharedStatus,
    command: String,
    cancel: &CancelToken,
) -> ShellReceipt {
    let cwd = status
        .lock()
        .expect("surface status lock")
        .status_base
        .as_ref()
        .map(|base| base.cwd.clone());
    let secrets = ego_tools::secrets::from_env();
    let mut masking = secrets.stream();
    let mut captured = Vec::new();
    let mut omitted = false;
    let mut last = None;
    let result = (|| {
        let cwd =
            cwd.ok_or_else(|| std::io::Error::other("owner shell has no active workspace"))?;
        crossterm::terminal::disable_raw_mode()?;
        ego_tools::exec::run_owner_shell(&command, &cwd, cancel, |bytes| {
            let mut out = std::io::stdout().lock();
            out.write_all(bytes)?;
            out.flush()?;
            last = bytes.last().copied();
            let masked = masking.push(bytes, false);
            let count = masked.len().min(CONTEXT_BYTES - captured.len());
            captured.extend_from_slice(&masked[..count]);
            omitted |= count < masked.len();
            Ok(())
        })
    })();
    let masked = masking.push(&[], true);
    let count = masked.len().min(CONTEXT_BYTES - captured.len());
    captured.extend_from_slice(&masked[..count]);
    omitted |= count < masked.len();
    let (ok, outcome) = match result {
        Ok(exit) => (
            exit.success(),
            match exit.code() {
                Some(code) => format!("exit {code}"),
                None => "terminated by signal".to_owned(),
            },
        ),
        Err(error) => (false, format!("owner shell failed: {error}")),
    };
    // Output may have no final newline. The composer must not overwrite it.
    let mut out = std::io::stdout().lock();
    if last.is_some_and(|byte| byte != b'\n') {
        let _ = writeln!(out);
    }
    let _ = writeln!(out, "[{outcome}]");
    let _ = out.flush();
    drop(out);
    editor.invalidate_prompt_position();
    // Reedline may re-enter raw mode for its next read; restore it here too
    // so queued surface output uses the same terminal mode as before handoff.
    if let Err(error) = crossterm::terminal::enable_raw_mode() {
        report_terminal_failure("restore raw mode after owner shell", error);
        cancel.cancel(CancelCause::Host);
    }
    let mut output = String::from_utf8_lossy(&captured).into_owned();
    if omitted {
        output.push_str(
            "\n[model context truncated after 256 KiB; terminal output was not truncated]",
        );
    }
    ShellReceipt {
        command,
        output,
        status: outcome,
        ok,
    }
}
