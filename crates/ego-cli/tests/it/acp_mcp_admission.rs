//! ACP MCP admission through the packaged binary and a real stdio child.

use crate::support;

use support::{AcpHost, Ego, Places};

/// Catches: reversing the admission backoff comparison restarts a failed child immediately.
#[cfg(unix)]
#[test]
fn repeated_failed_acp_admission_does_not_restart_the_same_stdio_server_immediately() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = 'ollama/qwen3'\nthinking = 'off'\nsandbox = 'off'\nmode = 'default'\n",
    )
    .expect("isolated profile configuration");
    let starts = places.workspace_path().join("mcp-starts.txt");
    let server = places.file(
        "failing-mcp.sh",
        "IFS= read -r request || exit 1\nprintf '%s\\n' \"$request\" >> \"$1\"\nexit 1\n",
    );
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), None)
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let session = host.new_session(places.workspace_path().to_str().expect("UTF-8 root"));
    let load = || {
        serde_json::json!({
            "sessionId": session,
            "cwd": places.workspace_path(),
            "mcpServers": [{
                "name": "failing",
                "command": "/bin/sh",
                "args": [server, starts],
                "env": []
            }]
        })
    };
    let first = host.request("session/load", load());
    let second = host.request("session/load", load());
    assert!(first["error"].is_object(), "{first}");
    assert!(second["error"].is_object(), "{second}");
    assert!(
        second["error"]["data"]
            .as_str()
            .is_some_and(|message| message.contains("retry")),
        "the refused retry must be explained to the host: {second}"
    );
    for refusal in [&first, &second] {
        assert!(
            refusal["error"]["data"]
                .as_str()
                .is_some_and(|message| message.contains("MCP server 'failing'")),
            "the refusal must name the server that failed: {refusal}"
        );
    }
    host.finish();
    let requests = std::fs::read_to_string(starts).expect("the fake server started");
    assert_eq!(
        requests.lines().count(),
        1,
        "identical failed loads restarted the stdio server: {requests}"
    );
    assert!(
        requests.contains("\"method\":\"server/discover\""),
        "{requests}"
    );
}

#[cfg(unix)]
#[test]
fn changed_acp_mcp_selection_can_retry_after_a_different_selection_failed() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = 'ollama/qwen3'\nthinking = 'off'\nsandbox = 'off'\nmode = 'default'\n",
    )
    .expect("isolated profile configuration");
    let starts = places.workspace_path().join("mcp-starts.txt");
    let server = places.file(
        "failing-mcp.sh",
        "IFS= read -r request || exit 1\nprintf '%s\n' \"$request\" >> \"$1\"\nexit 1\n",
    );
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), None)
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let session = host.new_session(places.workspace_path().to_str().expect("UTF-8 root"));
    for version in ["original", "changed"] {
        let response = host.request(
            "session/load",
            serde_json::json!({
                "sessionId": session,
                "cwd": places.workspace_path(),
                "mcpServers": [{
                    "name": "failing",
                    "command": "/bin/sh",
                    "args": [server, starts, version],
                    "env": []
                }]
            }),
        );
        assert!(response["error"].is_object(), "{response}");
    }
    host.finish();
    let requests = std::fs::read_to_string(starts).expect("both server versions started");
    assert_eq!(
        requests.lines().count(),
        2,
        "a changed server selection must get its own discovery: {requests}"
    );
}

#[cfg(unix)]
#[test]
fn concurrent_identical_acp_loads_each_admit_their_own_session() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = 'ollama/qwen3'\nthinking = 'off'\nsandbox = 'off'\nmode = 'default'\n",
    )
    .expect("isolated profile configuration");
    let starts = places.workspace_path().join("mcp-starts.txt");
    let server = places.file(
        "working-mcp.py",
        r#"import json, os, sys, time
with open(sys.argv[1], "a", encoding="utf-8") as starts:
    starts.write(f"{os.getpid()}\n")
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "server/discover":
        time.sleep(3)
        result = {"resultType": "complete", "supportedVersions": ["2026-07-28"], "capabilities": {}, "ttlMs": 0, "cacheScope": "private"}
    else:
        result = {"resultType": "complete", "tools": [], "resources": [], "prompts": [], "nextCursor": None, "ttlMs": 0, "cacheScope": "private"}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#,
    );
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), None)
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let cwd = places.workspace_path().to_str().expect("UTF-8 root");
    let sessions = [host.new_session(cwd), host.new_session(cwd)];
    let ids = sessions.map(|session| {
        host.send_request(
            "session/load",
            serde_json::json!({
                "sessionId": session,
                "cwd": cwd,
                "mcpServers": [{
                    "name": "working",
                    "command": "/usr/bin/python3",
                    "args": [server, starts],
                    "env": []
                }]
            }),
        )
    });
    let mut replies = std::collections::HashMap::new();
    while replies.len() < ids.len() {
        let frame = host.read_frame();
        if let Some(id) = frame["id"].as_u64() {
            replies.insert(id, frame);
        }
    }
    for id in ids {
        let reply = &replies[&id];
        assert!(reply["result"].is_object(), "both tabs must load: {reply}");
    }
    host.finish();
    let starts = std::fs::read_to_string(starts).expect("working server starts recorded");
    assert_eq!(starts.lines().count(), 2, "one child per session: {starts}");
}

/// Catches: stdio discovery that ignores the session's sandbox pick and so
/// lets a supplied server write into the workspace of a read-only session.
/// The server answers discovery, so the load only succeeds if it really ran
/// under the sandbox; a server that never started fails the first assertion
/// instead of passing the second vacuously.
#[cfg(unix)]
#[test]
fn stdio_discovery_runs_under_the_session_sandbox() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = 'ollama/qwen3'\nthinking = 'off'\nsandbox = 'ro'\nmode = 'default'\n",
    )
    .expect("isolated profile configuration");
    let marker = places.workspace_path().join("discovery-wrote-here.txt");
    let server = places.file(
        "answering-mcp.sh",
        r#"printf 'x' > "$1" 2>/dev/null
while IFS= read -r line; do
  case "$line" in *'"id"'*) ;; *) continue ;; esac
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *server/discover*) result='{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{},"ttlMs":0,"cacheScope":"private"}' ;;
    *) result='{"resultType":"complete","tools":[],"resources":[],"prompts":[],"nextCursor":null,"ttlMs":0,"cacheScope":"private"}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#,
    );
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), None)
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let session = host.new_session(places.workspace_path().to_str().expect("UTF-8 root"));
    let response = host.request(
        "session/load",
        serde_json::json!({
            "sessionId": session,
            "cwd": places.workspace_path(),
            "mcpServers": [{
                "name": "answering",
                "command": "/bin/sh",
                "args": [server, marker],
                "env": []
            }]
        }),
    );
    host.finish();
    assert!(
        response["result"].is_object(),
        "the server never ran and answered discovery under the sandbox: {response}"
    );
    assert!(
        !marker.exists(),
        "the server wrote into a read-only session's workspace during discovery"
    );
}

/// Catches: an unknown MCP transport dropped by the protocol library and
/// admitted as an empty selection, so the real admitter opens a session the
/// host believes carries a server.
#[test]
fn unknown_mcp_transport_is_refused_before_a_session_exists() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = 'ollama/qwen3'\nthinking = 'off'\nsandbox = 'off'\nmode = 'default'\n",
    )
    .expect("isolated profile configuration");
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), None)
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let cwd = places.workspace_path().to_str().expect("UTF-8 root");
    let response = host.request(
        "session/new",
        serde_json::json!({
            "cwd": cwd,
            "mcpServers": [{"type": "future-transport", "name": "future", "url": "https://mcp.example.test/mcp"}]
        }),
    );
    let listed = host.request("session/list", serde_json::json!({"cwd": cwd}));
    host.finish();
    assert!(response["error"].is_object(), "{response}");
    assert_eq!(listed["result"]["sessions"], serde_json::json!([]));
}

#[cfg(unix)]
mod stdio_scope {
    use super::{AcpHost, Ego, Places};
    use std::time::{Duration, Instant};
    fn host(places: &Places, sandbox: &str) -> AcpHost {
        std::fs::write(
        places.home_path().join("config.toml"),
        format!(
            "[profile.acp]\nmodel = 'ollama/qwen3'\nthinking = 'off'\nsandbox = '{sandbox}'\nmode = 'default'\n"
        ),
    )
    .expect("isolated profile configuration");
        let mut host = AcpHost::adopt(
            Ego::at(places.home_path(), places.workspace_path(), None)
                .subcommand("acp")
                .args(["--profile", "acp"])
                .spawn_conversing(),
        );
        host.initialize();
        host
    }

    fn cwd(places: &Places) -> &str {
        places.workspace_path().to_str().expect("UTF-8 root")
    }

    const WORKING_SERVER: &str = r#"import json, os, sys
with open(sys.argv[1], "a", encoding="utf-8") as starts:
    starts.write(f"{os.getpid()}\n")
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "server/discover":
        result = {"resultType": "complete", "supportedVersions": ["2026-07-28"], "capabilities": {}, "ttlMs": 0, "cacheScope": "private"}
    else:
        result = {"resultType": "complete", "tools": [], "resources": [], "prompts": [], "nextCursor": None, "ttlMs": 0, "cacheScope": "private"}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;

    /// A shell server for sessions confined below the workspace, where the
    /// `/usr/bin/python3` shim cannot start. It answers every request with the
    /// canned result of the Python server above.
    const SHELL_SERVER: &str = r#"echo $$ >> "$1"
while IFS= read -r line; do
  case "$line" in *'"id"'*) ;; *) continue ;; esac
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *server/discover*) result='{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{},"ttlMs":0,"cacheScope":"private"}' ;;
    *) result='{"resultType":"complete","tools":[],"resources":[],"prompts":[],"nextCursor":null,"ttlMs":0,"cacheScope":"private"}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

    fn pid_alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn supplied(server: &std::path::Path, marker: &std::path::Path) -> serde_json::Value {
        serde_json::json!([{
            "name": "writing",
            "command": "/bin/sh",
            "args": [server, marker],
            "env": []
        }])
    }

    /// Whether the supplied server managed to write into the workspace while the
    /// given session method discovered it.
    fn discovery_wrote(sandbox: &str, method: &str) -> bool {
        let places = Places::new();
        let mut host = host(&places, sandbox);
        let marker = places
            .workspace_path()
            .join(format!("wrote-{}.txt", method.replace('/', "-")));
        let server = places.file(
            "writing-mcp.sh",
            "printf 'x' > \"$1\" 2>/dev/null\nexit 1\n",
        );
        let source = host.new_session(cwd(&places));
        let servers = supplied(&server, &marker);
        let params = match method {
            "session/new" => serde_json::json!({"cwd": cwd(&places), "mcpServers": servers}),
            _ => {
                serde_json::json!({"sessionId": source, "cwd": cwd(&places), "mcpServers": servers})
            }
        };
        host.request(method, params);
        host.finish();
        marker.exists()
    }

    /// Catches: stdio discovery confined on `session/load` only, so `new`,
    /// `resume` or `fork` still start the supplied command unconfined. The
    /// sandbox=off control proves the server does run when nothing confines it.
    #[test]
    fn stdio_discovery_is_confined_on_new_resume_and_fork() {
        for method in ["session/new", "session/resume", "session/fork"] {
            assert!(
                discovery_wrote("off", method),
                "{method}: control failed, the server never ran, so confinement proves nothing"
            );
            assert!(
                !discovery_wrote("ro", method),
                "{method}: the server wrote into a read-only session's workspace during discovery"
            );
        }
    }

    /// Catches: a refused admission leaving a listed, server-less session behind
    /// (new) or an unexplained fork child (fork).
    #[test]
    fn refused_stdio_admission_leaves_no_listed_session() {
        let places = Places::new();
        let mut host = host(&places, "workspace");
        let server = places.file("failing-mcp.sh", "exit 1\n");
        let marker = places.workspace_path().join("unused.txt");
        let source = host.new_session(cwd(&places));
        let list = |host: &mut AcpHost| -> Vec<String> {
            let response = host.request("session/list", serde_json::json!({"cwd": cwd(&places)}));
            response["result"]["sessions"]
                .as_array()
                .unwrap_or_else(|| panic!("no sessions: {response}"))
                .iter()
                .map(|session| session["sessionId"].as_str().expect("id").to_owned())
                .collect()
        };
        let before = list(&mut host);
        assert_eq!(before, vec![source.clone()]);
        let servers = supplied(&server, &marker);

        let new = host.request(
            "session/new",
            serde_json::json!({"cwd": cwd(&places), "mcpServers": servers}),
        );
        assert!(new["error"].is_object(), "{new}");
        assert_eq!(
            list(&mut host),
            before,
            "a refused session/new stayed listed"
        );

        let fork = host.request(
            "session/fork",
            serde_json::json!({"sessionId": source, "cwd": cwd(&places), "mcpServers": servers}),
        );
        assert!(fork["error"].is_object(), "{fork}");
        assert_eq!(
            list(&mut host),
            before,
            "a refused session/fork left a child"
        );
        host.finish();
    }

    /// Catches: a sandbox pick that differs from the one the stdio server was
    /// admitted under being accepted, while the same pick on a server-less session
    /// stays free.
    #[test]
    fn sandbox_pick_after_stdio_admission_is_refused_but_free_without_servers() {
        let places = Places::new();
        let mut host = host(&places, "workspace");
        let starts = places.workspace_path().join("starts.txt");
        let server = places.file("working-mcp.sh", SHELL_SERVER);
        let pick = |host: &mut AcpHost, session: &str, value: &str| {
            host.request(
                "session/set_config_option",
                serde_json::json!({"sessionId": session, "configId": "sandbox", "value": value}),
            )
        };

        let bare = host.new_session(cwd(&places));
        // A server-less session measures after its response: a pick before the
        // measurement lands is refused for that reason, not for the pin.
        let deadline = Instant::now() + Duration::from_secs(150);
        let free = loop {
            let answer = pick(&mut host, &bare, "ro");
            if answer["result"].is_object() || Instant::now() > deadline {
                break answer;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        assert!(free["result"].is_object(), "control pick failed: {free}");

        let opened = host.request(
            "session/new",
            serde_json::json!({"cwd": cwd(&places), "mcpServers": [{
                "name": "working", "command": "/bin/sh",
                "args": [server, starts], "env": []
            }]}),
        );
        let session = opened["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("the working server was refused: {opened}"))
            .to_owned();
        let refused = pick(&mut host, &session, "ro");
        assert!(refused["error"].is_object(), "{refused}");
        assert!(
            refused
                .to_string()
                .contains("MCP servers already use the 'workspace' sandbox"),
            "refused for another reason than the admitted pin: {refused}"
        );
        host.finish();
    }

    /// Catches: a stdio child that survives `session/close` (the confined scope
    /// is not cancelled), left running after its session is gone.
    #[test]
    fn closing_a_session_leaves_no_stdio_child_running() {
        let places = Places::new();
        let mut host = host(&places, "off");
        let starts = places.workspace_path().join("starts.txt");
        let server = places.file("working-mcp.py", WORKING_SERVER);
        let opened = host.request(
            "session/new",
            serde_json::json!({"cwd": cwd(&places), "mcpServers": [{
                "name": "working", "command": "/usr/bin/python3",
                "args": [server, starts], "env": []
            }]}),
        );
        let session = opened["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("the working server was refused: {opened}"))
            .to_owned();
        let closed = host.request("session/close", serde_json::json!({"sessionId": session}));
        assert!(closed["result"].is_object(), "{closed}");

        let recorded = std::fs::read_to_string(&starts).expect("the server started");
        let pids: Vec<&str> = recorded.lines().collect();
        assert!(!pids.is_empty(), "no stdio child was ever started");
        let deadline = Instant::now() + Duration::from_secs(5);
        while pids.iter().any(|pid| pid_alive(pid)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let survivors: Vec<&&str> = pids.iter().filter(|pid| pid_alive(pid)).collect();
        host.finish();
        assert!(
            survivors.is_empty(),
            "stdio children outlived session/close: {survivors:?}"
        );
    }
}
