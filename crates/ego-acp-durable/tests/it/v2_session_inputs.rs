//! ACP v2 session inputs and v2 questions (plan Step 9, R#11 #12 #28 #29
//! #36 #37): permission subjects instead of invented tool calls, a form for
//! root confirmation, MCP over `http`, real roots and the standard system
//! prompt.

use agent_client_protocol_schema::v2;
use ego_acp_durable::permission::AcpPermissionAdapter;
use ego_acp_durable::question::AcpQuestionAdapter;
use ego_acp_durable::sandbox::AcpSandboxGrants;
use ego_acp_durable::serve::{mcp_servers_v2, session_input_capabilities_v2, session_inputs_v2};
use ego_core::config::SystemPromptMode;
use ego_core::event::id::ItemId;
use ego_core::permit::{CanonPath, SandboxAccess, SandboxGrant};
use ego_core::question::{
    QuestionAnswer, QuestionMode, QuestionOption, QuestionOutcome, QuestionRequest,
};
use serde_json::json;

fn absolute(name: &str) -> String {
    if cfg!(windows) {
        format!(r"C:\{name}")
    } else {
        format!("/{name}")
    }
}

fn new_session(extra: serde_json::Value) -> v2::NewSessionRequest {
    let mut request = json!({"cwd": absolute("work")});
    for (key, value) in extra.as_object().expect("object") {
        request[key] = value.clone();
    }
    serde_json::from_value(request).expect("a v2 session/new request")
}

fn code(error: &agent_client_protocol::Error) -> serde_json::Value {
    serde_json::to_value(error).expect("error JSON")["code"].clone()
}

#[test]
fn sandbox_denial_names_the_refused_command_as_its_subject() {
    // catches: the v2 sandbox question still hanging on an invented
    // `sandbox-…` tool call id that no streamed call ever had.
    let grant = SandboxGrant::new(CanonPath::new(absolute("etc/hosts")), SandboxAccess::Read);
    let cwd = std::path::PathBuf::from(absolute("work"));
    let request = AcpSandboxGrants::request_v2(
        &v2::SessionId::new("s-1"),
        &grant,
        "cat /etc/hosts",
        &cwd,
        true,
    );
    let wire = serde_json::to_value(&request).expect("request JSON");
    assert_eq!(wire["subject"]["type"], "command", "{wire}");
    assert_eq!(wire["subject"]["command"], "cat /etc/hosts", "{wire}");
    assert_eq!(wire["subject"]["cwd"], json!(cwd), "{wire}");
    assert!(wire["subject"].get("toolCallId").is_none(), "{wire}");
    assert!(!wire.to_string().contains("sandbox-0"), "{wire}");
    let ids: Vec<_> = wire["options"]
        .as_array()
        .expect("options")
        .iter()
        .map(|option| option["optionId"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(
        ids,
        [
            "sandbox-session",
            "sandbox-always",
            "sandbox-deny-always",
            "sandbox-deny"
        ]
    );
    assert!(
        wire["options"][0]["name"]
            .as_str()
            .is_some_and(|name| name.contains("for this session")),
        "the session-scoped answer must say its scope: {wire}"
    );
}

#[test]
fn tool_permission_names_the_streamed_tool_call_as_its_subject() {
    // catches: a v2 permission question detached from the call the operator
    // is watching, or a session-scoped answer that claims to be permanent.
    let item = ItemId::new();
    let request = AcpPermissionAdapter::permission_request_v2(
        &v2::SessionId::new("s-1"),
        item,
        "exec(ls)".to_owned(),
        &[],
        false,
        false,
    );
    let wire = serde_json::to_value(&request).expect("request JSON");
    assert_eq!(wire["subject"]["type"], "tool_call", "{wire}");
    assert_eq!(
        wire["subject"]["toolCall"]["toolCallId"],
        item.to_string(),
        "{wire}"
    );
    assert_eq!(wire["subject"]["toolCall"].get("_meta"), None, "{wire}");
    let session = wire["options"]
        .as_array()
        .expect("options")
        .iter()
        .find(|option| option["optionId"] == "allow-session")
        .expect("a session answer");
    assert!(
        session["name"]
            .as_str()
            .is_some_and(|name| name.contains("this session"))
    );
}

#[test]
fn root_confirmation_is_a_form_elicitation() {
    // catches: v2 root confirmation sent as a permission request on a fake
    // `root-…` tool call.
    let question = QuestionRequest::new(
        "Add /data as a root?",
        QuestionMode::Single,
        vec![
            QuestionOption::new("permanent", "Always"),
            QuestionOption::new("session", "This session"),
            QuestionOption::new("deny", "Deny"),
        ],
        false,
    );
    let request = AcpQuestionAdapter::root_confirmation_v2(&v2::SessionId::new("s-1"), &question);
    let wire = serde_json::to_value(&request).expect("request JSON");
    assert_eq!(wire["mode"], "form", "{wire}");
    assert_eq!(wire["sessionId"], "s-1", "{wire}");
    let schema = &wire["requestedSchema"];
    assert_eq!(schema["required"], json!(["answer"]), "{wire}");
    let choices: Vec<_> = schema["properties"]["answer"]["oneOf"]
        .as_array()
        .expect("titled choices")
        .iter()
        .map(|choice| choice["const"].as_str().expect("const").to_owned())
        .collect();
    assert_eq!(choices, ["permanent", "session", "deny"]);
    assert!(!wire.to_string().contains("root-"), "{wire}");

    let accepted: v2::CreateElicitationResponse =
        serde_json::from_value(json!({"action":"accept","content":{"answer":"session"}}))
            .expect("accept");
    assert_eq!(
        AcpQuestionAdapter::root_confirmation_outcome_v2(&question, &accepted).expect("outcome"),
        QuestionOutcome::Answered(QuestionAnswer::Single("session".to_owned()))
    );
    let invented: v2::CreateElicitationResponse =
        serde_json::from_value(json!({"action":"accept","content":{"answer":"forever"}}))
            .expect("accept");
    assert!(AcpQuestionAdapter::root_confirmation_outcome_v2(&question, &invented).is_err());
}

#[test]
fn http_mcp_server_with_a_bearer_header_is_admitted() {
    // catches: the standard http fallback refused on v2, or its per-session
    // Authorization header dropped before admission.
    let servers: Vec<v2::McpServer> = serde_json::from_value(json!([{
        "type": "http",
        "name": "tuicommander",
        "url": "http://127.0.0.1:43210/mcp",
        "headers": [{"name": "Authorization", "value": "Bearer session-token"}],
    }]))
    .expect("v2 servers");
    let admitted = mcp_servers_v2(&servers).expect("an http server is admitted");
    let wire = serde_json::to_value(&admitted).expect("servers JSON");
    assert_eq!(wire[0]["type"], "http", "{wire}");
    assert_eq!(wire[0]["url"], "http://127.0.0.1:43210/mcp", "{wire}");
    assert_eq!(
        wire[0]["headers"],
        json!([{"name": "Authorization", "value": "Bearer session-token"}]),
        "{wire}"
    );
    let capabilities = serde_json::to_value(session_input_capabilities_v2()).expect("JSON");
    assert!(capabilities["mcp"]["http"].is_object(), "{capabilities}");
}

#[test]
fn sse_mcp_transport_is_refused_on_v2() {
    // catches: v2 silently accepting the removed `sse` transport.
    let server = json!({"type":"sse","name":"old","url":"http://127.0.0.1:1/sse","headers":[]});
    let request = new_session(json!({"mcpServers": [server.clone()]}));
    let error = session_inputs_v2(&request).expect_err("refused");
    assert_eq!(code(&error), -32602, "{server}: {error:?}");
}

#[test]
fn acp_mcp_server_is_admitted_and_advertised_on_v2() {
    // catches: v2 still refusing the MCP-over-ACP priority channel with
    // -32602, its serverId lost in the mapping, or the capability unadvertised.
    let request = new_session(json!({
        "mcpServers": [{"type":"acp","name":"tuicommander","serverId":"srv-1"}]
    }));
    let inputs = session_inputs_v2(&request).expect("an acp server is admitted");
    let wire = serde_json::to_value(&inputs.mcp_servers).expect("servers JSON");
    assert_eq!(
        wire,
        json!([{"type":"acp","name":"tuicommander","serverId":"srv-1"}])
    );
    let capabilities = serde_json::to_value(session_input_capabilities_v2()).expect("JSON");
    assert_eq!(capabilities["mcp"]["acp"], json!({}), "{capabilities}");
}

#[test]
fn additional_directories_become_roots_after_cwd() {
    // catches: additionalDirectories read as a single read-only upload
    // directory instead of the session roots `[cwd, ...]`.
    let request = new_session(json!({
        "additionalDirectories": [absolute("a"), absolute("b"), absolute("a"), absolute("work")],
    }));
    let inputs = session_inputs_v2(&request).expect("inputs");
    let expected: Vec<std::path::PathBuf> = ["work", "a", "b"]
        .iter()
        .map(|name| absolute(name).into())
        .collect();
    assert_eq!(inputs.roots, expected);
    assert_eq!(inputs.cwd(), expected[0]);

    let relative = new_session(json!({"additionalDirectories": ["relative/dir"]}));
    assert_eq!(
        code(&session_inputs_v2(&relative).expect_err("refused")),
        -32602
    );
}

#[test]
fn system_prompt_append_is_applied_and_override_is_refused() {
    // catches: the standard `systemPrompt` ignored, or `override` silently
    // treated as `append` (the standard requires an error).
    let request = new_session(json!({
        "systemPrompt": {"mode": "append", "content": [
            {"type": "text", "text": "Answer in English."},
            {"type": "text", "text": "Be brief."},
        ]},
    }));
    let prompt = session_inputs_v2(&request)
        .expect("inputs")
        .prompt
        .and_then(|options| options.system_prompt)
        .expect("an appended system prompt");
    assert_eq!(prompt.mode, SystemPromptMode::Append);
    assert_eq!(prompt.text, "Answer in English.\nBe brief.");

    for refused in [
        json!({"mode": "override", "content": [{"type": "text", "text": "x"}]}),
        json!({"mode": "append", "content": [{"type": "text", "text": "@/etc/passwd"}]}),
    ] {
        let request = new_session(json!({"systemPrompt": refused.clone()}));
        let error = session_inputs_v2(&request).expect_err("refused");
        assert_eq!(code(&error), -32602, "{refused}: {error:?}");
    }
    let capabilities = serde_json::to_value(session_input_capabilities_v2()).expect("JSON");
    assert!(capabilities["systemPrompt"].is_object(), "{capabilities}");
    assert!(
        capabilities["systemPrompt"].get("mode").is_none(),
        "{capabilities}"
    );
}

#[test]
fn hands_on_question_addresses_the_session_only_for_an_opted_in_host() {
    use ego_acp_durable::question::CapabilityCapture;
    use ego_core::question::{AskQuestionTool, Elicitor, HumanInputTool};

    // Catches: opt-in lost between initialize and the model-visible question schema,
    // or a host's Decline and Cancel being collapsed into the same result.
    for (host, advertised) in [
        (json!({"elicitation":{"form":{}}}), false),
        (
            json!({"_meta":{"it.straus.tuicommander/intervention":true}}),
            false,
        ),
        (
            json!({"elicitation":{"form":{}}, "_meta":{"it.straus.tuicommander/intervention":true}}),
            true,
        ),
        (
            json!({"elicitation":{"form":{}}, "_meta":{"it.straus.tuicommander/intervention":"true"}}),
            false,
        ),
    ] {
        let mut capabilities = CapabilityCapture::default();
        capabilities.capture_initialize_v2(&serde_json::from_value(host.clone()).unwrap());
        let adapter = AcpQuestionAdapter::new(
            agent_client_protocol_schema::v1::SessionId::new("schema-session"),
            capabilities,
        );
        let descriptor = AskQuestionTool.descriptor_for_host(adapter.intervention_available());
        assert_eq!(
            descriptor.parameters["properties"]
                .get("intervention")
                .is_some(),
            advertised,
            "{host}"
        );
        assert_eq!(
            descriptor.description.contains("set intervention"),
            advertised,
            "{host}"
        );
    }
    let v1 = AcpQuestionAdapter::new(
        agent_client_protocol_schema::v1::SessionId::new("v1-session"),
        CapabilityCapture::form(),
    );
    assert!(
        AskQuestionTool
            .descriptor_for_host(v1.intervention_available())
            .parameters["properties"]
            .get("intervention")
            .is_none()
    );
    for (action, outcome) in [
        (
            "accept",
            QuestionOutcome::Answered(QuestionAnswer::Form(serde_json::Map::new())),
        ),
        ("decline", QuestionOutcome::Declined),
        ("cancel", QuestionOutcome::Cancelled),
    ] {
        let response = serde_json::from_value(json!({"action": action})).unwrap();
        assert_eq!(
            AcpQuestionAdapter::intervention_outcome_v2(&response).unwrap(),
            outcome,
            "{action}"
        );
    }

    let question = AskQuestionTool
        .parse(json!({
            "prompt": "Check the preview",
            "mode": { "form": { "schema": { "type": "object", "properties": {} } } },
            "options": [], "free_text": false,
            "intervention": { "kind": "preview", "target": "review.html" }
        }))
        .unwrap();
    let mut capability = CapabilityCapture::default();
    let mut host = v2::ClientCapabilities::new().elicitation(
        v2::ElicitationCapabilities::new().form(v2::ElicitationFormCapabilities::new()),
    );
    capability.capture_initialize_v2(&host);
    let session = agent_client_protocol_schema::v1::SessionId::new("chat-session");
    let question_id = ItemId::new();
    assert!(
        AcpQuestionAdapter::new(session.clone(), capability)
            .intervention_request(question_id, &question)
            .unwrap()
            .is_none()
    );
    host.meta = Some(serde_json::Map::from_iter([(
        "it.straus.tuicommander/intervention".to_owned(),
        json!(true),
    )]));
    capability.capture_initialize_v2(&host);
    let request = AcpQuestionAdapter::new(session, capability)
        .intervention_request(question_id, &question)
        .unwrap()
        .unwrap();
    let wire = serde_json::to_value(request).unwrap();
    assert_eq!(wire["sessionId"], "chat-session");
    assert_eq!(wire["mode"], "form");
    assert_eq!(
        wire["_meta"]["it.straus.tuicommander/intervention"],
        json!({"kind":"preview", "target":"review.html"})
    );
}
