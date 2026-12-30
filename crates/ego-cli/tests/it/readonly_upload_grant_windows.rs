#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

use crate::support::{Places, Plan, Reply, Stub, text, tool_call};

fn configure(places: &Places) {
    std::fs::write(
        places.home_path().join("config.toml"),
        "model='ollama/qwen3'\nthinking='off'\nroots=[]\nmode='yolo'\n",
    )
    .unwrap();
}

fn call(id: &str, tool: &str, params: serde_json::Value) -> Reply {
    Reply::Sse(tool_call(id, tool, &params.to_string()))
}

fn directory(parent: &Path) -> PathBuf {
    let path = parent.join("Launch Notes Directory");
    std::fs::create_dir(&path).unwrap();
    // Build the expected drive spelling from the real directory, not from
    // the production converter or a possibly short-named Windows TEMP value.
    let canonical = path.canonicalize().unwrap();
    PathBuf::from(canonical.to_str().unwrap().strip_prefix(r"\\?\").unwrap())
}

// Catches: the canonical verbatim spelling refuses every ordinary Windows grant.
#[test]
fn ordinary_grants_keep_named_access_through_builtin_and_exec_paths() {
    let temp = tempfile::tempdir().unwrap();
    let directory = directory(temp.path());
    let source = directory.join("attachment.txt");
    let written = directory.join("written.txt");
    let executed = directory.join("executed.txt");
    let powershell = PathBuf::from(std::env::var("SystemRoot").unwrap())
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    // This fixture checks named access, not PowerShell startup latency.
    let timeout_ms = 30_000_u64;
    for (flag, suffix, writable) in [
        ("--read-only-dir", "", false),
        ("--allow-dir", ":ro", false),
        ("--allow-dir", ":rw", true),
    ] {
        std::fs::write(&source, "WINDOWS-UPLOAD").unwrap();
        let places = Places::new();
        configure(&places);
        let phases = places.home_path().join("exec-read-phases.tsv");
        // Record only fixture-owned process milestones; publish them only on
        // failure. Script completion is not an OS process-exit observation.
        let command = format!(
            r#"$diag = '{}';
$created = [System.Diagnostics.Process]::GetCurrentProcess().StartTime.ToUniversalTime();
function Trace-Phase($phase, $at) {{
    [System.IO.File]::AppendAllText($diag, ("{{0}}`t{{1:O}}`t{{2:F3}}`t{{3}}`n" -f $phase, $at, ($at - $created).TotalMilliseconds, $PID))
}}
Trace-Phase 'spawn' $created;
Trace-Phase 'script_entry' ([DateTime]::UtcNow);
$first = $true;
Get-Content -LiteralPath '{}' | ForEach-Object {{
    if ($first) {{ Trace-Phase 'first_output_ready' ([DateTime]::UtcNow); $first = $false }}
    $_
}} -End {{ Trace-Phase 'script_complete' ([DateTime]::UtcNow) }}"#,
            phases.display().to_string().replace('\'', "''"),
            source.display().to_string().replace('\'', "''"),
        );
        let exec_read_argv = [
            powershell.to_str().unwrap().to_owned(),
            "-NoLogo".to_owned(),
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            command,
        ];
        let mut completions = vec![
            call("read_upload", "read", json!({"files":[{"path":source}]})),
            call(
                "write_upload",
                "write",
                json!({"files":[{"path":written,"contents":"BUILTIN-WRITE"}]}),
            ),
            call(
                "exec_read",
                "exec",
                json!({"argv":exec_read_argv,"timeout_ms":timeout_ms}),
            ),
        ];
        if writable {
            completions.push(call(
                "exec_write",
                "exec",
                json!({"argv":[powershell,"-NoLogo","-NoProfile","-NonInteractive","-Command",format!("Set-Content -LiteralPath '{}' -Value EXEC-WRITE -Encoding ASCII -NoNewline", executed.display())],"timeout_ms":timeout_ms}),
            ));
        }
        completions.push(Reply::Sse(text("Finished.")));
        let stub = Stub::start(Plan {
            completions,
            ..Plan::default()
        });
        let grant = format!("{}{suffix}", directory.display());
        // Windows has no confined exec backend. Explicit off is required; this
        // checks path identity, not an OS guarantee against unconfined writes.
        let mut invocation = places.ego(&stub).env("EGO_LOG", "warn");
        // The native shell control only completes with this platform group.
        // Keep unrelated user/provider settings out of the cleared fixture.
        for name in ego_core::environment::WINDOWS_PLATFORM_ENV {
            if let Ok(value) = std::env::var(name) {
                invocation = invocation.env(name, &value);
            }
        }
        let invocation_started = std::time::Instant::now();
        let finished = invocation
            .args(["--sandbox", "off", flag, &grant, "Inspect upload"])
            .run();
        let invocation_elapsed = invocation_started.elapsed();
        assert_eq!(
            finished.code,
            Some(0),
            "{flag} {grant}: {}",
            finished.stderr
        );
        let generations = stub.generations();
        assert!(generations[1].to_string().contains("WINDOWS-UPLOAD"));
        if writable {
            assert_eq!(std::fs::read_to_string(&written).unwrap(), "BUILTIN-WRITE");
            assert_eq!(std::fs::read_to_string(&executed).unwrap(), "EXEC-WRITE");
        } else {
            assert!(!written.exists());
            assert!(
                generations[2]
                    .to_string()
                    .contains("inside a read-only root")
            );
        }
        let read_result = generations[3]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool" && message["tool_call_id"] == "exec_read")
            .unwrap()
            .to_string();
        assert!(
            read_result.contains("WINDOWS-UPLOAD"),
            "{read_result}\nexec_read diagnostic: powershell={powershell:?}; \
             source={source:?}; flag={flag}; grant={grant}; \
             ego_invocation_elapsed={invocation_elapsed:?}; timeout_ms={timeout_ms}; \
             phases(stage,UTC,ms_since_process_creation,pid)={:?}; \
             missing milestones mean unobserved, not proof the stage did not run; \
             first_output_ready precedes pipe delivery; script_complete is not OS exit; \
             the retained deadline record below \
             owns child_exited/stdout_drained/stderr_drained at the deadline.\n\
             captured_owner_stderr: {}",
            std::fs::read_to_string(&phases)
                .map_err(|error| (error.raw_os_error(), error.to_string())),
            finished.stderr
        );
    }
}

// Catches: accepting an ordinary spelling accidentally admits an alias too.
#[test]
fn ordinary_grants_still_refuse_aliases_and_parent_components() {
    let temp = tempfile::tempdir().unwrap();
    let directory = directory(temp.path());
    let symlink = temp.path().join("symlink");
    std::os::windows::fs::symlink_dir(&directory, &symlink).unwrap();
    let junction = temp.path().join("junction");
    let result = Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&junction)
        .arg(&directory)
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    let casing = directory.with_file_name("launch notes directory");
    let parent = directory.join("..").join("Launch Notes Directory");
    let mut aliases = vec![symlink, junction, casing, parent];
    let short = Command::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(
            "(New-Object -ComObject Scripting.FileSystemObject).GetFolder('{}').ShortPath",
            directory.display().to_string().replace('\'', "''")
        ))
        .output()
        .unwrap();
    assert_eq!(short.status.code(), Some(0), "{short:?}");
    let short = PathBuf::from(String::from_utf8(short.stdout).unwrap().trim());
    if short != directory {
        assert_eq!(
            short.canonicalize().unwrap(),
            directory.canonicalize().unwrap()
        );
        aliases.push(short);
    } else {
        eprintln!("8.3 alias unavailable: the lab filesystem returned the long spelling");
    }
    for alias in aliases {
        for (flag, suffix) in [("--read-only-dir", ""), ("--allow-dir", ":rw")] {
            let places = Places::new();
            configure(&places);
            let stub = Stub::start(Plan::default());
            let grant = format!("{}{suffix}", alias.display());
            let finished = places
                .ego(&stub)
                .args(["--sandbox", "off", flag, &grant, "Refuse alias"])
                .run();
            assert_eq!(finished.code, Some(2), "{grant}: {}", finished.stderr);
            assert!(
                finished.stderr.contains("requires an"),
                "{}",
                finished.stderr
            );
            assert_eq!(stub.generations().len(), 0);
        }
    }
}
