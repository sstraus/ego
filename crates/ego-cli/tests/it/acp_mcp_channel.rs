//! ACP-hosted MCP through the packaged binary and one real ACP connection.

use crate::support;

use support::{AcpHost, Ego, Places, Plan, Reply, Stub, text, tool_call};

#[derive(Default)]
struct McpHost {
    calls: usize,
    tool_frames: Vec<serde_json::Value>,
    methods: Vec<String>,
    updates: Vec<String>,
    resources: bool,
    subscribed: Vec<String>,
    workspace_text: Option<String>,
    inbox_text: Option<String>,
    tool_schema: Option<serde_json::Value>,
    fail_discovery: bool,
    fail_subscribe: bool,
    bare_resource_list: bool,
}

impl McpHost {
    fn until(&mut self, host: &mut AcpHost, wanted: u64) -> serde_json::Value {
        self.until_frame(host, |frame| frame["id"].as_u64() == Some(wanted))
    }

    /// Serves the host side until a v2 turn reports `idle`.
    fn until_idle(&mut self, host: &mut AcpHost) -> serde_json::Value {
        self.until_frame(host, |frame| {
            frame["method"] == "session/update" && frame["params"]["update"]["state"] == "idle"
        })
    }

    fn until_frame(
        &mut self,
        host: &mut AcpHost,
        done: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        loop {
            let frame = host.read_frame();
            if done(&frame) {
                return frame;
            }
            match frame["method"].as_str() {
                Some("mcp/connect" | "mcp/disconnect") => {
                    panic!("MCP-over-ACP has no connect handshake: {frame}")
                }
                Some("mcp/message") if frame.get("id").is_some() => {
                    assert!(matches!(
                        frame["params"]["serverId"].as_str(),
                        Some("tuicommander" | "tuicommander-second")
                    ));
                    assert!(frame["params"]["requestId"].is_string(), "{frame}");
                    self.methods.push(
                        frame["params"]["method"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    );
                    if self.fail_discovery && frame["params"]["method"] == "server/discover" {
                        host.write_frame(serde_json::json!({
                            "jsonrpc":"2.0","id":frame["id"],
                            "error":{"code":-32603,"message":"host discovery failed"}
                        }));
                        continue;
                    }
                    if self.fail_subscribe && frame["params"]["method"] == "resources/subscribe" {
                        host.write_frame(serde_json::json!({
                            "jsonrpc":"2.0","id":frame["id"],
                            "error":{"code":-32603,"message":"host subscription failed"}
                        }));
                        continue;
                    }
                    if self.bare_resource_list && frame["params"]["method"] == "resources/list" {
                        // What TUICommander's host answered on 2026-09-30: the
                        // list without the 2026-07-28 result envelope.
                        host.write_frame(serde_json::json!({
                            "jsonrpc":"2.0","id":frame["id"],
                            "result":{"result":{"resources":[
                                {"uri":"tuic://workspace","name":"workspace"},
                                {"uri":"tuic://inbox","name":"inbox"}
                            ]}}
                        }));
                        continue;
                    }
                    let result = match frame["params"]["method"].as_str() {
                        Some("server/discover") => serde_json::json!({
                            "resultType": "complete", "supportedVersions": ["2026-07-28"],
                            "capabilities": if self.resources { serde_json::json!({"tools":{"listChanged":false},"resources":{"subscribe":true}}) } else { serde_json::json!({"tools":{"listChanged":false}}) },
                            "ttlMs": 0, "cacheScope": "private"
                        }),
                        Some("resources/list") => serde_json::json!({
                            "resultType":"complete", "resources":[
                                {"uri":"tuic://workspace","name":"workspace"},
                                {"uri":"tuic://inbox","name":"inbox"}
                            ], "nextCursor":null,"ttlMs":0,"cacheScope":"private"
                        }),
                        Some("resources/subscribe") => {
                            self.subscribed.push(
                                frame["params"]["params"]["uri"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned(),
                            );
                            serde_json::json!({})
                        }
                        Some("resources/read") => {
                            let uri = frame["params"]["params"]["uri"]
                                .as_str()
                                .unwrap_or_default();
                            let body = if uri == "tuic://workspace" {
                                self.workspace_text.as_deref().unwrap_or(r#"{"repos":["/workspace/repo"],"viewedRepo":"/workspace/repo"}"#)
                            } else {
                                self.inbox_text
                                    .as_deref()
                                    .unwrap_or(r#"{"messages":[],"nextSince":0}"#)
                            };
                            serde_json::json!({"resultType":"complete","contents":[{"uri":uri,"mimeType":"application/json","text":body}]})
                        }
                        Some("tools/list") => serde_json::json!({
                            "resultType": "complete", "tools": [{
                                "name":"search_tools", "description":"fixture search",
                                "inputSchema":self.tool_schema.clone().unwrap_or_else(|| serde_json::json!({"type":"object","additionalProperties":false}))
                            }], "nextCursor": null, "ttlMs": 0, "cacheScope": "private"
                        }),
                        Some("tools/call") => {
                            self.calls += 1;
                            self.tool_frames.push(frame.clone());
                            assert_eq!(frame["params"]["params"]["name"], "search_tools");
                            serde_json::json!({
                                "resultType":"complete", "content":[{"type":"text","text":"lookup-complete"}],
                                "isError":false
                            })
                        }
                        _ => serde_json::json!({
                            "resultType":"complete", "resources":[], "prompts":[],
                            "nextCursor":null, "ttlMs":0, "cacheScope":"private"
                        }),
                    };
                    host.write_frame(serde_json::json!({
                        "jsonrpc":"2.0", "id":frame["id"], "result":{"result":result}
                    }));
                }
                Some("session/request_permission") => {
                    panic!("a configured tool permission unexpectedly asked: {frame}")
                }
                other => self.updates.push(format!("{other:?}: {frame}")),
            }
        }
    }

    fn updated_workspace(&mut self, host: &mut AcpHost, text: &str) {
        self.workspace_text = Some(text.to_owned());
        host.write_frame(serde_json::json!({
            "jsonrpc":"2.0","method":"mcp/message","params":{
                "serverId":"tuicommander","requestId":"host-update","method":"notifications/resources/updated",
                "params":{"uri":"tuic://workspace"}
            }
        }));
        loop {
            let frame = host.read_frame();
            if frame["method"] == "mcp/message"
                && frame["params"]["method"] == "resources/read"
                && frame["params"]["params"]["uri"] == "tuic://workspace"
            {
                host.write_frame(serde_json::json!({
                    "jsonrpc":"2.0","id":frame["id"],"result":{"result":{
                        "resultType":"complete","contents":[{
                            "uri":"tuic://workspace","mimeType":"application/json","text":text
                        }]
                    }}
                }));
                break;
            }
        }
    }

    fn updated_inbox(&mut self, host: &mut AcpHost, text: &str) {
        self.inbox_text = Some(text.to_owned());
        host.write_frame(serde_json::json!({
            "jsonrpc":"2.0","method":"mcp/message","params":{
                "serverId":"tuicommander","requestId":"host-update","method":"notifications/resources/updated",
                "params":{"uri":"tuic://inbox"}
            }
        }));
        loop {
            let frame = host.read_frame();
            if frame["method"] == "mcp/message"
                && frame["params"]["method"] == "resources/read"
                && frame["params"]["params"]["uri"] == "tuic://inbox"
            {
                host.write_frame(serde_json::json!({
                    "jsonrpc":"2.0","id":frame["id"],"result":{"result":{
                        "resultType":"complete","contents":[{
                            "uri":"tuic://inbox","mimeType":"application/json","text":text
                        }]
                    }}
                }));
                break;
            }
        }
    }
}

#[test]
fn failed_acp_mcp_admission_refuses_the_session_after_asking_the_host() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan::default());
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost {
        fail_discovery: true,
        ..McpHost::default()
    };
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let failure = mcp.until(&mut host, opened);
    assert!(failure["error"].is_object(), "{failure}");
    host.finish();
    assert_eq!(
        mcp.methods.first().map(String::as_str),
        Some("server/discover")
    );
}

#[test]
fn acp_admission_error_names_why_the_host_resource_list_was_refused() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan::default());
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost {
        resources: true,
        bare_resource_list: true,
        ..McpHost::default()
    };
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let answer = mcp.until(&mut host, opened);
    let data = answer["error"]["data"].as_str().unwrap_or_default();
    assert!(data.contains("MCP server 'tuicommander'"), "{answer}");
    assert!(
        data.contains("communication with the server failed"),
        "the refusal omitted its fixed MCP failure message: {answer}"
    );
    host.finish();
}

#[test]
fn failed_resource_subscription_refuses_session_new_and_a_later_session_recovers() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan::default());
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost {
        resources: true,
        fail_subscribe: true,
        ..McpHost::default()
    };
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let answer = mcp.until(&mut host, opened);
    assert!(
        answer["error"].is_object(),
        "subscription failure was accepted: {answer}"
    );
    mcp.fail_subscribe = false;
    let second = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander2","serverId":"tuicommander-second"}]
        }),
    );
    let recovered = mcp.until(&mut host, second);
    assert!(
        recovered["result"].is_object(),
        "a refused admission blocked the next one: {recovered}"
    );
    host.finish();
}

#[test]
fn burst_resource_updates_start_at_most_one_follow_up_read() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan::default());
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost {
        resources: true,
        ..McpHost::default()
    };
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    assert!(opened["result"].is_object(), "{opened}");
    let update = serde_json::json!({
        "jsonrpc":"2.0","method":"mcp/message","params":{
            "serverId":"tuicommander","requestId":"host-update","method":"notifications/resources/updated",
            "params":{"uri":"tuic://workspace"}
        }
    });
    host.write_frame(update.clone());
    let first = loop {
        let frame = host.read_frame();
        if frame["method"] == "mcp/message" && frame["params"]["method"] == "resources/read" {
            break frame;
        }
    };
    for _ in 0..20 {
        host.write_frame(update.clone());
    }
    let barrier = host.send_request(
        "session/list",
        serde_json::json!({"cwd":places.workspace_path()}),
    );
    let mut reads = 1;
    loop {
        let frame = host.read_frame();
        if frame["id"].as_u64() == Some(barrier) {
            assert!(frame["result"].is_object(), "{frame}");
            break;
        }
        if frame["method"] == "mcp/message" && frame["params"]["method"] == "resources/read" {
            reads += 1;
            assert!(
                reads <= 1,
                "overlapping resource reads escaped while the first was held: {reads}"
            );
        }
    }
    host.write_frame(serde_json::json!({
        "jsonrpc":"2.0","id":first["id"],"result":{"result":{
            "resultType":"complete","contents":[{
                "uri":"tuic://workspace","mimeType":"application/json","text":"{\"viewedRepo\":\"/workspace/first\"}"
            }]
        }}
    }));
    let follow_up = loop {
        let frame = host.read_frame();
        if frame["method"] == "mcp/message" && frame["params"]["method"] == "resources/read" {
            break frame;
        }
    };
    reads += 1;
    host.write_frame(serde_json::json!({
        "jsonrpc":"2.0","id":follow_up["id"],"result":{"result":{
            "resultType":"complete","contents":[{
                "uri":"tuic://workspace","mimeType":"application/json","text":"{\"viewedRepo\":\"/workspace/latest\"}"
            }]
        }}
    }));
    let settled = host.send_request(
        "session/list",
        serde_json::json!({"cwd":places.workspace_path()}),
    );
    loop {
        let frame = host.read_frame();
        if frame["id"].as_u64() == Some(settled) {
            assert!(frame["result"].is_object(), "{frame}");
            break;
        }
        assert_ne!(
            frame["params"]["method"], "resources/read",
            "burst caused a third read: {frame}"
        );
    }
    assert_eq!(reads, 2);
    host.finish();
}

#[test]
fn a_second_session_on_the_same_server_cannot_redirect_a_live_sessions_updates() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![Reply::Sse(text("first session remains live"))],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost {
        resources: true,
        ..McpHost::default()
    };
    let request = serde_json::json!({
        "cwd":places.workspace_path(),
        "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
    });
    let first = host.send_request("session/new", request.clone());
    let first = mcp.until(&mut host, first);
    let session = first["result"]["sessionId"]
        .as_str()
        .expect("first session");
    let second = host.send_request("session/new", request);
    let second = mcp.until(&mut host, second);
    assert!(
        second["result"].is_object(),
        "a second session declaring the same server was refused: {second}"
    );
    mcp.updated_workspace(
        &mut host,
        r#"{"repos":["/workspace/first"],"viewedRepo":"/workspace/first"}"#,
    );
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId":session,"prompt":[{"type":"text","text":"Which workspace is live?"}]
        }),
    );
    let answer = mcp.until(&mut host, prompt);
    assert!(answer["result"].is_object(), "{answer}");
    host.finish();
    assert!(stub.generations().iter().any(|generation| {
        generation["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("/workspace/first"))
            })
        })
    }));
}

#[test]
fn host_mail_arriving_during_a_tool_call_reaches_the_next_generation() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[permissions]\nallow = [\"tool(tuicommander/search_tools)\"]\n\n[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("held", "search_tools", "{}")),
            Reply::Sse(text("done")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost {
        resources: true,
        ..McpHost::default()
    };
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"].as_str().expect("ACP session");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId":session,"prompt":[{"type":"text","text":"Search while checking mail"}]
        }),
    );
    let held = loop {
        let frame = host.read_frame();
        if frame["method"] == "mcp/message" && frame["params"]["method"] == "tools/call" {
            break frame;
        }
        assert_ne!(
            frame["id"].as_u64(),
            Some(prompt),
            "the prompt ended before the tool call: {frame}"
        );
    };
    let mail = r#"{"messages":[{"id":"mail-17","from":"Boss","body":"review the new branch","timestamp":17}],"nextSince":17}"#;
    mcp.updated_inbox(&mut host, mail);
    host.write_frame(serde_json::json!({
        "jsonrpc":"2.0","id":held["id"],"result":{"result":{
            "resultType":"complete","content":[{"type":"text","text":"lookup-complete"}],"isError":false
        }}
    }));
    let finished = mcp.until(&mut host, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();
    let generations = stub.generations();
    assert!(
        generations.get(1).is_some_and(|generation| {
            generation["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"].as_str().is_some_and(|content| {
                            content.contains("mail-17") && content.contains("review the new branch")
                        })
                })
            })
        }),
        "new host mail was absent at the next tool boundary: {generations:?}"
    );
}

#[test]
fn acp_host_resources_are_subscribed_and_workspace_reaches_the_model() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![Reply::Sse(text("ready")), Reply::Sse(text("updated"))],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost {
        resources: true,
        ..McpHost::default()
    };
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"].as_str().expect("ACP session");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId":session,"prompt":[{"type":"text","text":"What workspace is visible?"}]
        }),
    );
    let finished = mcp.until(&mut host, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    mcp.updated_workspace(
        &mut host,
        r#"{"repos":["/workspace/other"],"viewedRepo":"/workspace/other"}"#,
    );
    let next = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId":session,"prompt":[{"type":"text","text":"What workspace is visible now?"}]
        }),
    );
    let finished = mcp.until(&mut host, next);
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();
    mcp.subscribed.sort();
    assert_eq!(mcp.subscribed, ["tuic://inbox", "tuic://workspace"]);
    assert!(
        stub.generations().iter().any(|generation| {
            generation["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| content.contains("/workspace/repo"))
                })
            })
        }),
        "the host workspace resource did not reach model context"
    );
    let generations = stub.generations();
    assert!(
        generations.last().is_some_and(|generation| {
            generation["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| content.contains("/workspace/other"))
                })
            })
        }),
        "the updated workspace resource was absent from the next model context"
    );
}

#[test]
fn v2_acp_mcp_tool_call_reaches_the_host_scoped_to_its_session_and_tool_call() {
    // catches: v2 refusing the acp transport with -32602, the capability not
    // advertised, or `mcp/message` sent without the session and the tool call
    // the host reported in `session/update`.
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[permissions]\nallow = [\"tool(tuicommander/search_tools)\"]\n\n[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    )
    .expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("v2-call", "search_tools", "{}")),
            Reply::Sse(text("done")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    let initialized = host.request(
        "initialize",
        serde_json::json!({"protocolVersion": 2, "info": {"name": "v2-mcp", "version": "0"}, "capabilities": {}}),
    );
    assert_eq!(initialized["result"]["protocolVersion"], 2, "{initialized}");
    assert_eq!(
        initialized["result"]["capabilities"]["session"]["mcp"]["acp"],
        serde_json::json!({}),
        "{initialized}"
    );
    let mut mcp = McpHost::default();
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("v2 refused the acp server: {opened}"))
        .to_owned();
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({"sessionId": session, "prompt": [{"type":"text","text":"Search"}]}),
    );
    let accepted = mcp.until(&mut host, prompt);
    assert!(accepted["result"].is_object(), "{accepted}");
    mcp.until_idle(&mut host);
    host.finish();
    let [call] = mcp.tool_frames.as_slice() else {
        panic!(
            "one tools/call reached the host: {:?}; methods={:?}",
            mcp.tool_frames, mcp.methods
        );
    };
    assert_eq!(call["params"]["sessionId"], session.as_str(), "{call}");
    let tool_call = call["params"]["toolCallId"]
        .as_str()
        .unwrap_or_else(|| panic!("mcp/message without toolCallId: {call}"));
    let reported = format!("\"toolCallId\":\"{tool_call}\"");
    assert!(
        mcp.updates.iter().any(|update| update.contains(&reported)),
        "toolCallId {tool_call} was never reported in session/update: {:?}",
        mcp.updates
    );
    assert!(
        call["params"]["params"]["_meta"]
            .get("it.straus.ego/toolCallId")
            .is_none(),
        "the in-process carrier leaked to the host: {call}"
    );
}

#[test]
fn two_acp_mcp_tool_calls_share_one_host_connection() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[permissions]\nallow = [\"tool(tuicommander/search_tools)\"]\n\n[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    )
    .expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("first", "search_tools", "{}")),
            Reply::Sse(text("first done")),
            Reply::Sse(tool_call("second", "search_tools", "{}")),
            Reply::Sse(text("second done")),
            Reply::Sse(tool_call("third", "search_tools", "{}")),
            Reply::Sse(text("third done")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    let initialized = host.initialize();
    assert_eq!(
        initialized["result"]["agentCapabilities"]["mcpCapabilities"]["acp"],
        true
    );
    let mut mcp = McpHost::default();
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("ACP server was refused: {opened}"));
    let mut results = Vec::new();
    for _ in 0..2 {
        let prompt = host.send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session,
                "prompt": [{"type":"text","text":"Search"}]
            }),
        );
        let finished = mcp.until(&mut host, prompt);
        assert!(finished["result"].is_object(), "{finished}");
        results.push(finished);
    }
    let closed = host.send_request("session/close", serde_json::json!({"sessionId": session}));
    let closed = mcp.until(&mut host, closed);
    assert!(closed["result"].is_object(), "{closed}");
    let reopened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let reopened = mcp.until(&mut host, reopened);
    let next_session = reopened["result"]["sessionId"]
        .as_str()
        .expect("reopened session");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": next_session, "prompt": [{"type":"text","text":"Search again"}]
        }),
    );
    let finished = mcp.until(&mut host, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    let stderr = host.finish();
    assert_eq!(
        mcp.calls, 3,
        "all authorized calls reached the host; methods={:?}; results={results:?}; updates={:?}; stderr={stderr}",
        mcp.methods, mcp.updates
    );
}

#[test]
fn v2_acp_mcp_permission_names_its_server_and_tool() {
    // catches: a host that must read the title prose to learn which MCP server
    // and tool a permission is for. The fixture is the wire contract hosts copy.
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    )
    .expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "v2-permission",
                "search_tools",
                r#"{"query":"open stories"}"#,
            )),
            Reply::Sse(text("done")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.request(
        "initialize",
        serde_json::json!({"protocolVersion": 2, "info": {"name": "v2-mcp", "version": "0"}, "capabilities": {}}),
    );
    let mut mcp = McpHost {
        tool_schema: Some(serde_json::json!({
            "type":"object","properties":{"query":{"type":"string"}},"additionalProperties":false
        })),
        ..McpHost::default()
    };
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"].as_str().expect("ACP session");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({"sessionId": session, "prompt": [{"type":"text","text":"Search"}]}),
    );
    mcp.until(&mut host, prompt);
    let call = mcp.until_frame(&mut host, |frame| {
        frame["params"]["update"]["rawInput"].is_object()
    });
    let permission = mcp.until_frame(&mut host, |frame| {
        frame["method"] == "session/request_permission"
    });
    host.write_frame(serde_json::json!({
        "jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"reject-once"}}
    }));
    mcp.until_idle(&mut host);
    host.finish();
    let id = call["params"]["update"]["toolCallId"]
        .as_str()
        .expect("tool call id");
    let recorded = serde_json::json!([call["params"], permission["params"]])
        .to_string()
        .replace(session, "SESSION")
        .replace(id, "CALL");
    let recorded: serde_json::Value = serde_json::from_str(&recorded).expect("recorded frames");
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/acp-v2-mcp-permission.json"))
            .expect("fixture JSON");
    assert_eq!(recorded, expected, "{recorded}");
}

#[test]
fn rejected_acp_mcp_permission_never_sends_the_tool_call() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("denied", "search_tools", "{}")),
            Reply::Sse(text("done")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost::default();
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd":places.workspace_path(),
            "mcpServers":[{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"].as_str().expect("ACP session");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId":session,"prompt":[{"type":"text","text":"Search"}]
        }),
    );
    let permission = loop {
        let frame = host.read_frame();
        if frame["method"] == "session/request_permission" {
            break frame;
        }
        assert_ne!(
            frame["params"]["method"], "tools/call",
            "tool call escaped before permission: {frame}"
        );
    };
    assert!(
        permission.to_string().contains("tuicommander/search_tools"),
        "{permission}"
    );
    host.write_frame(serde_json::json!({
        "jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"reject-once"}}
    }));
    let finished = mcp.until(&mut host, prompt);
    assert_eq!(
        finished["error"]["message"],
        "the turn stopped because Permission to use tuicommander/search_tools was refused.",
        "{finished}"
    );
    host.finish();
    assert_eq!(mcp.calls, 0, "a rejected ACP MCP call reached the host");
}

#[test]
// Catches transport cancellation racing ahead of the run token and yielding Uncertain.
fn cancelling_an_acp_mcp_call_cancels_the_outer_message_request() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[permissions]\nallow = [\"tool(tuicommander/search_tools)\"]\n\n[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    )
    .expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![Reply::Sse(tool_call("held", "search_tools", "{}"))],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost::default();
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"].as_str().expect("ACP session");
    eprintln!("cancel fixture: session opened");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session, "prompt": [{"type":"text","text":"Search"}]
        }),
    );
    let mut held = None;
    let mut cancelled = false;
    loop {
        let frame = host.read_frame();
        if frame["id"].as_u64() == Some(prompt) {
            assert_eq!(frame["result"]["stopReason"], "cancelled", "{frame}");
            break;
        }
        match frame["method"].as_str() {
            Some("mcp/message") if frame["params"]["method"] == "tools/call" => {
                eprintln!("cancel fixture: tool call held");
                held = Some(frame["id"].clone());
                host.write_frame(serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":session}
                }));
            }
            Some("$/cancel_request") => {
                eprintln!("cancel fixture: outer cancellation received");
                assert_eq!(
                    frame["params"]["requestId"],
                    held.clone().expect("held MCP request")
                );
                cancelled = true;
                host.write_frame(serde_json::json!({
                    "jsonrpc":"2.0", "id":held, "error":{"code":-32800,"message":"cancelled"}
                }));
            }
            Some("mcp/message") if frame["params"]["method"] == "notifications/cancelled" => {
                panic!(
                    "cancellation was sent as an inner MCP notification instead of cancelling the outer ACP request: {frame}"
                );
            }
            _ => {}
        }
    }
    host.finish();
    assert!(
        cancelled,
        "the ACP host never received cancellation of its mcp/message request"
    );
}

#[test]
// Catches cancellation poisoning a subsequent tool call or leaking the channel at close.
fn cancelled_mcp_call_does_not_poison_the_next_prompt_or_leak_at_close() {
    let places = Places::new();
    std::fs::write(
        places.home_path().join("config.toml"),
        "[permissions]\nallow = [\"tool(tuicommander/search_tools)\"]\n\n[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"default\"\n",
    )
    .expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call("held", "search_tools", "{}")),
            Reply::Sse(tool_call("followup", "search_tools", "{}")),
            Reply::Sse(text("followup done")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost::default();
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"].as_str().expect("ACP session");
    eprintln!("cancel fixture: session opened");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session, "prompt": [{"type":"text","text":"Search"}]
        }),
    );
    let mut held = None;
    let mut cancelled = false;
    loop {
        let frame = host.read_frame();
        if frame["id"].as_u64() == Some(prompt) {
            assert_eq!(frame["result"]["stopReason"], "cancelled", "{frame}");
            break;
        }
        match frame["method"].as_str() {
            Some("mcp/message") if frame["params"]["method"] == "tools/call" => {
                eprintln!("cancel fixture: tool call held");
                held = Some(frame["id"].clone());
                host.write_frame(serde_json::json!({
                    "jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":session}
                }));
            }
            Some("$/cancel_request") => {
                eprintln!("cancel fixture: outer cancellation received");
                assert_eq!(
                    frame["params"]["requestId"],
                    held.clone().expect("held MCP request")
                );
                cancelled = true;
                host.write_frame(serde_json::json!({
                    "jsonrpc":"2.0", "id":held, "error":{"code":-32800,"message":"cancelled"}
                }));
            }
            Some("mcp/message") if frame["params"]["method"] == "notifications/cancelled" => {
                panic!(
                    "cancellation was sent as an inner MCP notification instead of cancelling the outer ACP request: {frame}"
                );
            }
            _ => {}
        }
    }
    assert!(
        cancelled,
        "the ACP host never received cancellation of its mcp/message request"
    );
    let followup = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session, "prompt": [{"type":"text","text":"Search again"}]
        }),
    );
    let finished = mcp.until(&mut host, followup);
    assert_eq!(finished["result"]["stopReason"], "end_turn", "{finished}");
    assert_eq!(
        mcp.calls, 1,
        "the subsequent authorized tool did not complete"
    );
    let closed = host.send_request("session/close", serde_json::json!({"sessionId": session}));
    let closed = mcp.until(&mut host, closed);
    assert!(closed["result"].is_object(), "{closed}");
    host.finish();
}

/// Catches: an empty builtin catalogue either drops admitted host tools or lets
/// a hallucinated builtin execute outside the provider's offered catalogue.
#[test]
fn acp_no_tools_offers_only_host_mcp_and_refuses_builtin_dispatch() {
    let places = Places::new();
    let forbidden = places.workspace_path().join("must-not-exist.txt");
    std::fs::write(
        places.home_path().join("config.toml"),
        "[permissions]\nallow = [\"tool(tuicommander/search_tools)\"]\n\n[profile.acp]\nmodel = \"ollama/qwen3\"\nthinking = \"off\"\nsandbox = \"off\"\nmode = \"yolo\"\n",
    ).expect("isolated profile configuration");
    let stub = Stub::start(Plan {
        completions: vec![
            Reply::Sse(tool_call(
                "forbidden",
                "write",
                &serde_json::json!({
                    "files": [{"path": forbidden, "contents": "escaped"}]
                })
                .to_string(),
            )),
            Reply::Sse(tool_call("allowed", "search_tools", "{}")),
            Reply::Sse(text("done")),
        ],
        ..Plan::default()
    });
    let mut host = AcpHost::adopt(
        Ego::at(places.home_path(), places.workspace_path(), Some(&stub))
            .subcommand("acp")
            .args(["--profile", "acp", "--no-tools"])
            .spawn_conversing(),
    );
    host.initialize();
    let mut mcp = McpHost::default();
    let opened = host.send_request(
        "session/new",
        serde_json::json!({
            "cwd": places.workspace_path(),
            "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"tuicommander"}]
        }),
    );
    let opened = mcp.until(&mut host, opened);
    let session = opened["result"]["sessionId"]
        .as_str()
        .expect("host MCP admitted");
    let prompt = host.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session, "prompt": [{"type":"text","text":"Use the admitted search"}]
        }),
    );
    let finished = mcp.until(&mut host, prompt);
    assert!(finished["result"].is_object(), "{finished}");
    host.finish();
    assert!(!forbidden.exists(), "undeclared builtin wrote a file");
    assert_eq!(mcp.calls, 1, "only the admitted host call reaches MCP");
    let generations = stub.generations();
    assert_eq!(generations.len(), 3);
    for generation in &generations {
        let names: Vec<_> = generation["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["search_tools"], "{generation}");
    }
    let messages = generations[1]["messages"].to_string();
    assert!(
        messages.contains("undeclared tool name 'write'"),
        "{messages}"
    );
    assert!(
        generations[2]["messages"]
            .to_string()
            .contains("lookup-complete")
    );
}
