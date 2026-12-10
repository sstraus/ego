use super::*;

// Catches: rendered descriptions drift when the shared limits or wording change.
#[test]
fn builtin_limit_descriptions_match_published_text() {
    use ego_tools::tools::{
        EditTool, ExecMonitorTool, ReadTool, ReadToolResult, WebFetch, WriteTool,
    };
    let descriptions = [
        (
            Typed(WriteTool).descriptor().description,
            "Replace 1 to 16 complete files in order. All operations require admission before writing; execution stops on the first error.",
        ),
        (
            Typed(EditTool).descriptor().description,
            "Edit 1 to 16 existing UTF-8 files in order using exact original-text chunks. All operations require admission before writing; execution stops on the first error. replace_all=true requires one chunk, replaces original non-overlapping matches, and limits input and output to 16 MiB.",
        ),
        (
            Typed(ReadTool).descriptor().description,
            "Read 1 to 16 named files. Results are ordered JSON, bounded to 32 KiB in total. Use max_lines for smaller text pages (default 2000 lines per file). Continue with next_offset; PDF offsets count extracted-text bytes. Images require offset zero and return whole PNG or JPEG blocks, up to 64 MiB total.",
        ),
        (
            Typed(ExecMonitorTool).descriptor().description,
            "Watch new complete output lines of a background exec ID owned by this session, without polling. Set pattern to a regular expression to receive only matching lines; omit it to receive every new line. Queued lines enter your context at the next step boundary, and wake an idle interactive session. Each delivery has at most max_lines lines (default 20, at most 100) and 4096 bytes; lines longer than 512 bytes are cut, and later lines are counted as omitted. An owned exec that has already settled returns a normal no-new-output receipt; use exec_status for its output and outcome. The monitor ends when the exec settles or is cancelled; calling exec_monitor again for the same ID replaces the pattern and limit, but only exec_cancel removes the monitor. Without a pattern, every delivery can start a new turn of an idle session until the exec settles; use a pattern for servers and long builds. Match failure lines too and set until_ms to detect hangs",
        ),
        (
            Typed(ReadToolResult).descriptor().description,
            "Read one fixed 32 KiB page of truncated tool output owned by this session (exec, MCP results, child answers). Copy the exact full-output reference from a prior tool result and use original-byte offsets to continue; offset defaults to zero. Do not invent references",
        ),
        (
            Typed(WebFetch).descriptor().description,
            "Fetch public HTTP(S) text, or text from a local or LAN address the owner approved, or convert HTML to text; return a cited source in 30 seconds. Output is at most 32 KiB unless max_output_kib requests up to 256 KiB; input is independently limited to 8 MiB. No credentials. Up to 5 redirects on the same scheme, host and port are followed; any other redirect returns a destination for a fresh policy-checked web_fetch call, never inherited authority.",
        ),
    ];
    for (actual, published) in descriptions {
        assert_eq!(actual, published);
    }
}

// Catches: a drifted omission limit, changed receipt keys, or reordered outcomes.
#[test]
fn batch_write_and_edit_publish_ordered_model_receipts() {
    let ws = Workspace::in_mode(Mode::Edits);
    ws.file("boundary", &"x".repeat(64 * 1024));
    ws.file("large", &"x".repeat(64 * 1024 + 1));
    let written = ws
        .call_result(
            "write",
            json!({"files": [
                {"path": "small", "contents": "old\n"},
                {"path": "large", "contents": "new\n"},
                {"path": "boundary", "contents": "new\n"}
            ]}),
        )
        .unwrap();
    assert_eq!(
        written.model_text(),
        json!({"files": [
            {"index": 0, "path": "small", "status": "completed", "bytes": 4,
             "summary": " (+1 -0 lines)", "notice": null},
            {"index": 1, "path": "large", "status": "completed", "bytes": 4,
             "summary": " (diff omitted: the replaced file is over 64 KiB, not text, or protected)", "notice": null},
            {"index": 2, "path": "boundary", "status": "completed", "bytes": 4,
             "summary": " (+1 -1 lines)", "notice": null}
        ]})
        .to_string()
    );

    ws.file("later", "old");
    let missing_text = ws.root.join("large").canonicalize().unwrap();
    let edited = ws
        .call_result(
            "edit",
            json!({"files": [
                {"path": "small", "chunks": [{"old_string": "old", "new_string": "changed"}]},
                {"path": "large", "chunks": [{"old_string": "missing", "new_string": "changed"}]},
                {"path": "later", "chunks": [{"old_string": "old", "new_string": "changed"}]}
            ]}),
        )
        .unwrap_err()
        .into_failed_result();
    assert_eq!(
        edited.model_text(),
        json!({"files": [
            {"index": 0, "path": "small", "status": "completed", "occurrences": 1,
             "summary": " (+1 -1 lines)", "notice": null},
            {"index": 1, "path": "large", "status": "failed",
             "error": format!("invalid params: that text is not in {}", missing_text.display()),
             "possibly_modified": false},
            {"index": 2, "path": "later", "status": "unattempted"}
        ]})
        .to_string()
    );
    for (path, expected) in [("small", "changed\n"), ("large", "new\n"), ("later", "old")] {
        assert_eq!(
            std::fs::read_to_string(ws.root.join(path)).unwrap(),
            expected,
            "{path}"
        );
    }
}
