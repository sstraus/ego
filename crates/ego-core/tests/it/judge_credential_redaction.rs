use crate::support;

fn disclosed(argv: &[&str]) -> String {
    let argv = argv
        .iter()
        .map(|word| (*word).to_owned())
        .collect::<Vec<_>>();
    let request = support::judge_request(&support::judge_call(&argv), &Default::default());
    serde_json::to_string(&request.messages).unwrap()
}

// Catches: curl -suUSER:PASS bypasses the attached -u credential redaction.
#[test]
fn clustered_curl_user_password_must_not_be_disclosed_to_judge() {
    for argv in [
        vec![
            "curl",
            "-sualice:private-password",
            "https://api.example.com",
        ],
        vec![
            "bash",
            "-c",
            "curl -sualice:private-password https://api.example.com",
        ],
    ] {
        let wire = disclosed(&argv);
        assert!(
            !wire.contains("private-password"),
            "cross-provider wire contains clustered curl user credential"
        );
    }
}

// Catches: retaining Slack webhook URL paths releases the bearer credential to another provider.
#[test]
fn webhook_url_path_credential_must_not_be_disclosed_to_judge() {
    for argv in [
        vec![
            "curl",
            "https://hooks.slack.com/services/T000/B000/private-webhook-token",
        ],
        vec![
            "bash",
            "-c",
            "curl 'https://hooks.slack.com/services/T000/B000/private-webhook-token'",
        ],
    ] {
        let wire = disclosed(&argv);
        assert!(
            !wire.contains("private-webhook-token"),
            "cross-provider wire contains webhook URL bearer credential"
        );
        assert!(wire.contains("hooks.slack.com"));
    }
}

// Catches: HTTP-only projection releases other URL schemes' userinfo and bearer paths.
#[test]
fn non_http_url_credentials_must_not_be_disclosed_to_judge() {
    let mut leaks = Vec::new();
    for url in [
        "ftp://alice:private-password@files.example.com/private-path-token",
        "git+ssh://alice:private-password@git.example.com/private-path-token",
    ] {
        for argv in [
            vec!["curl".into(), url.into()],
            vec!["bash".into(), "-c".into(), format!("curl {url}")],
            vec!["bash".into(), "-c".into(), format!("curl '{url}'")],
        ] {
            let borrowed = argv.iter().map(String::as_str).collect::<Vec<_>>();
            let wire = disclosed(&borrowed);
            if wire.contains("private-password") || wire.contains("private-path-token") {
                leaks.push(argv);
            }
        }
    }
    assert!(
        leaks.is_empty(),
        "URL credentials disclosed to judge: {leaks:?}"
    );
}

fn judged_mcp_parameters(parameters: serde_json::Value, main: &str) -> serde_json::Value {
    use ego_core::config::{Mode, ModelRef};
    use ego_core::generator::types::ContentBlock;
    use ego_core::mcp::{McpAdmissionFingerprint, McpOperationKind, McpSubject};
    use ego_core::permit::judge::{JudgeConfig, JudgeInput, JudgeTaskContext};
    use ego_core::permit::{
        CanonPath, Confinement, Escalation, ExecCaps, ForeignToolId, InvocationDigest, OpName,
        PreparedCall, RunConfinement,
    };
    let call = PreparedCall::mcp_acp(
        McpSubject::Tool {
            server: "tuic".into(),
            name: "call_tool".into(),
        },
        McpOperationKind::CallTool,
        vec![(
            ForeignToolId::new("tuic", "call_tool").unwrap(),
            InvocationDigest::from_bytes(&serde_json::to_vec(&parameters).unwrap()),
        )],
        McpAdmissionFingerprint::new("capture", "call_tool", "schema").unwrap(),
        "transport",
        "tuic",
        &parameters,
    )
    .unwrap();
    // A UUID in the parameters is evidence only: the call keeps its risk class.
    assert_eq!(
        ego_core::permit::analysis::assess(&call).class,
        ego_core::permit::analysis::RiskClass::Unknown
    );
    let input = JudgeInput::new(
        &call,
        &RunConfinement::new(
            Confinement::Workspace,
            false,
            CanonPath::new(support::WORKSPACE),
        )
        .unwrap(),
        ExecCaps::READ_SCOPED,
        &Escalation::ModeAsks {
            mode: Mode::Auto,
            op: OpName::Opaque,
            path: CanonPath::new(support::WORKSPACE),
        },
    );
    let judge = JudgeConfig {
        identity: ModelRef("openai-codex/judge".into()),
        request_model: "judge".into(),
        max_output_tokens: Some(512),
    };
    let request = input.request_with_context(
        &judge,
        &JudgeTaskContext::default(),
        Some(&ModelRef(main.into())),
    );
    let ContentBlock::Text { text } = &request.messages.messages()[1].content[0] else {
        panic!("judge facts are text");
    };
    let facts: serde_json::Value = serde_json::from_str(
        text.trim_start_matches("<untrusted_action_json>\n")
            .trim_end_matches("\n</untrusted_action_json>"),
    )
    .unwrap();
    facts["call"]["mcp"]["parameters"].clone()
}

// Catches: a message recipient UUID reaches the same-provider judge as
// `<secret:high-entropy>`, so the judge cannot match it to the parent the task
// names and escalates every managed RESULT; and a fix that releases a UUID to
// another provider (including under digest-suffixed MCP keys), under a
// secret-named key, or in a near-UUID shape.
#[test]
fn same_provider_judge_sees_uuid_identifiers_and_secrets_stay_redacted() {
    const PARENT: &str = "7db28356-1bb8-4660-9896-0b652ed03b24";
    const UNRELATED: &str = "0A1B2C3D-4E5F-4061-8273-94A5B6C7D8E9";
    let parameters = serde_json::json!({
        "tool_name": "agent_send",
        "arguments": {
            "to": PARENT,
            "cc": UNRELATED,
            "recipient_sha256": PARENT,
            "nested": [{"recipient_digest": UNRELATED}],
            "api_key": PARENT,
            "simple_form": "7db283561bb8466098960b652ed03b24",
            "trailing": "7db28356-1bb8-4660-9896-0b652ed03b24x",
            "misplaced": "7db283561-bb8-4660-9896-0b652ed03b24",
            "opaque": "a8Fk2LmQ9xZr4TbW7nYc1VdE6sHj3PuK",
            "message": "RESULT done"
        }
    });
    let same = judged_mcp_parameters(parameters.clone(), "openai-codex/main");
    assert_eq!(
        same,
        serde_json::json!({
            "tool_name": "agent_send",
            "arguments": {
                "to": PARENT,
                "cc": UNRELATED,
                "recipient_sha256": PARENT,
                "nested": [{"recipient_digest": UNRELATED}],
                "api_key": "<secret:redacted>",
                "simple_form": "<secret:high-entropy>",
                "trailing": "<secret:high-entropy>",
                "misplaced": "<secret:high-entropy>",
                "opaque": "<secret:high-entropy>",
                "message": "RESULT done"
            }
        })
    );
    let cross = judged_mcp_parameters(parameters, "anthropic/main");
    assert_eq!(
        cross,
        serde_json::json!({
            "tool_name": "agent_send",
            "arguments": {
                "to": "<secret:high-entropy>",
                "cc": "<secret:high-entropy>",
                "recipient_sha256": "<secret:high-entropy>",
                "nested": [{"recipient_digest": "<secret:high-entropy>"}],
                "api_key": "<secret:redacted>",
                "simple_form": "<secret:high-entropy>",
                "trailing": "<secret:high-entropy>",
                "misplaced": "<secret:high-entropy>",
                "opaque": "<secret:high-entropy>",
                "message": "RESULT done"
            }
        })
    );
}
