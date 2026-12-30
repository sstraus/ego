#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

// Diagnose the fixture's shell outside the adapter without changing its deadline.
fn shell_control(label: &str, command: &mut Command) {
    let stdout = tempfile::tempfile().unwrap();
    let stderr = tempfile::tempfile().unwrap();
    command
        .stdin(Stdio::piped())
        .stdout(stdout.try_clone().unwrap())
        .stderr(stderr.try_clone().unwrap());
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    drop(child.stdin.take());
    let spawned = started.elapsed();
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break (status, false);
        }
        if started.elapsed() >= Duration::from_secs(5) {
            child.kill().unwrap();
            break (child.wait().unwrap(), true);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let elapsed = started.elapsed();
    // File-backed output keeps diagnostic collection from waiting on pipe EOF.
    let read = |mut file: std::fs::File| {
        use std::io::{Read, Seek};
        file.rewind().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    use std::io::Write;
    writeln!(
        std::io::stderr(),
        "shell control {label}: spawn={spawned:?} elapsed={elapsed:?} timed_out={timed_out} status={status} stdout={:?} stderr={:?}",
        read(stdout),
        read(stderr)
    )
    .unwrap();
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
    for (flag, suffix, writable) in [
        ("--read-only-dir", "", false),
        ("--allow-dir", ":ro", false),
        ("--allow-dir", ":rw", true),
    ] {
        std::fs::write(&source, "WINDOWS-UPLOAD").unwrap();
        let places = Places::new();
        configure(&places);
        let exec_read_argv = [
            powershell.to_str().unwrap().to_owned(),
            "-NoLogo".to_owned(),
            "-NoProfile".to_owned(),
            "-NonInteractive".to_owned(),
            "-Command".to_owned(),
            format!("Get-Content -LiteralPath '{}'", source.display()),
        ];
        if suffix.is_empty() {
            shell_control(
                "powershell Get-Content with stdin EOF",
                Command::new(&exec_read_argv[0]).args(&exec_read_argv[1..]),
            );
            shell_control(
                "cmd type with stdin EOF",
                Command::new("cmd.exe")
                    .args(["/d", "/c", "type"])
                    .arg(&source),
            );
        }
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
                json!({"argv":exec_read_argv,"timeout_ms":5000}),
            ),
        ];
        if writable {
            completions.push(call(
                "exec_write",
                "exec",
                json!({"argv":[powershell,"-NoLogo","-NoProfile","-NonInteractive","-Command",format!("Set-Content -LiteralPath '{}' -Value EXEC-WRITE -Encoding ASCII -NoNewline", executed.display())],"timeout_ms":5000}),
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
        let finished = places
            .ego(&stub)
            .env("EGO_LOG", "warn")
            .args(["--sandbox", "off", flag, &grant, "Inspect upload"])
            .run();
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
            "{read_result}\nstderr: {}",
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
