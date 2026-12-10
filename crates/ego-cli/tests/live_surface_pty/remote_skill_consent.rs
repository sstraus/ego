use super::*;
use serde_json::json;

const SKILL_URI: &str = "skill://release-notes/SKILL.md";
const SKILL_MD: &str =
    "---\nname: release-notes\ndescription: Draft release notes\n---\n\nREMOTE-SKILL-1268\n";
const SESSION_CHOICE: &str = "Allow this exact version for this session";

fn configure_remote_skill(ego: &Ego) {
    let listing = json!({
        "resultType": "complete",
        "skills": [{
            "uri": SKILL_URI,
            "frontmatter": {"name": "release-notes", "description": "Draft release notes"},
            "resources": [{
                "uri": SKILL_URI,
                "digest": format!("sha256:{}", ego_core::digest::sha256_hex(SKILL_MD.as_bytes())),
                "size": SKILL_MD.len()
            }]
        }],
        "ttlMs": 0,
        "cacheScope": "private"
    });
    let read = json!({
        "resultType": "complete",
        "contents": [{"uri": SKILL_URI, "mimeType": "text/markdown", "text": SKILL_MD}],
        "ttlMs": 0,
        "cacheScope": "private"
    });
    let server = ego.file(
        "skills-server.sh",
        &format!(
            r#"while IFS= read -r line; do
  id=${{line#*\"id\":}}
  id=${{id%%,*}}
  case "$line" in
    *server/discover*) result='{{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{{"resources":{{}},"extensions":{{"io.modelcontextprotocol/skills":{{}}}}}},"ttlMs":0,"cacheScope":"private"}}' ;;
    *resources/list*) result='{{"resultType":"complete","resources":[],"ttlMs":0,"cacheScope":"private"}}' ;;
    *skills/list*) result='{listing}' ;;
    *resources/read*) result='{read}' ;;
    *) continue ;;
  esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":%s}}\n' "$id" "$result"
done
"#,
        ),
    );
    ego.home_file(
        "config.toml",
        &format!(
            "[mcp.servers.docs]\ntransport='stdio'\ncommand='/bin/sh'\nargs=[{:?}]\nskills=true\n",
            server.display().to_string()
        ),
    );
}

// Catches: "for this session" suppresses the consent question after /clear.
#[test]
fn remote_skill_session_consent_asks_again_after_clear() {
    let invoke = |id| {
        Reply::Sse(tool_call(
            id,
            "mcp_skill",
            r#"{"kind":"invoke","name":"docs:release-notes"}"#,
        ))
    };
    let stub = Stub::start(Plan {
        completions: vec![
            invoke("first"),
            Reply::Sse(text("FIRST-SKILL-TURN-DONE")),
            invoke("repeat"),
            Reply::Sse(text("REPEAT-SKILL-TURN-DONE")),
            invoke("fresh"),
            Reply::Sse(text("FRESH-SKILL-TURN-DONE")),
        ],
        ..Plan::default()
    });
    let ego = Ego::against(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--session-id",
        support::FIXTURE_SESSION_ID,
        "--mode",
        "yolo",
        "--sandbox",
        "off",
    ]);
    configure_remote_skill(&ego);
    let mut session = modal_session_on(ego, stub);
    session.press(b"load skill\r");
    session.wait(SESSION_CHOICE);
    session.press(b"3");
    session.wait("FIRST-SKILL-TURN-DONE");

    session.press(b"load it again\r");
    until_prompt_after_reply(
        &session.reader,
        &mut session.output,
        b"REPEAT-SKILL-TURN-DONE",
    );
    assert!(
        session.stub.generations()[3]
            .to_string()
            .contains("REMOTE-SKILL-1268"),
        "the same session must reuse its grant and load the verified skill body"
    );

    session.press(b"/clear\r");
    until_prompt_after_reply(
        &session.reader,
        &mut session.output,
        b"Conversation cleared",
    );
    session.press(b"load skill in the new conversation\r");
    let visible = until_screen(
        &session.reader,
        &mut session.output,
        (MODAL_ROWS, MODAL_COLS),
        |visible| visible.contains(SESSION_CHOICE) || visible.contains("FRESH-SKILL-TURN-DONE"),
    );
    let asked_again = visible.contains(SESSION_CHOICE);
    if asked_again {
        session.press(b"1");
        session.wait("FRESH-SKILL-TURN-DONE");
    }
    session.finish();
    assert!(asked_again, "fresh conversation skipped consent: {visible}");
}
