use super::*;

// Catches: the command-line prompt is submitted past the composer, so the
// interactive transcript shows the banner and then Working or tool output
// without ever showing what was asked (1223-4eaa).
#[test]
fn command_line_prompt_is_the_first_conversation_row() {
    let stub = Stub::start(Plan {
        completions: vec![Reply::Sse(text("SEEDED-1223-ANSWER"))],
        ..Plan::default()
    });
    let prompt = "SEEDED-1223-PROMPT explain the fixture";
    let ego = Ego::against(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--sandbox",
        "off",
        "--mode",
        "yolo",
        "--trust-workspace",
        prompt,
    ]);
    let (session, mut input, reader) = PtySession::start(&ego, 40, 120, Some((40, 120)));
    let mut output = Vec::new();
    until_normalized(&reader, &mut output, 0, "SEEDED-1223-ANSWER");
    until_prompt_from(&reader, &mut output, 0);
    drain_until_quiet(&reader, &mut output);
    let mut screen = vt100::Parser::new(40, 120, 1_000);
    screen.process(&output);
    let rows = screen.screen().contents();
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());

    let echo = format!("> {prompt}");
    let lines = rows.lines().collect::<Vec<_>>();
    let shown = lines.iter().filter(|line| line.trim_end() == echo).count();
    assert_eq!(shown, 1, "prompt row shown {shown} times: {rows}");
    let identity = lines
        .iter()
        .position(|line| line.contains(concat!("ego ", env!("CARGO_PKG_VERSION"))))
        .expect("startup identity");
    let row = lines
        .iter()
        .position(|line| line.trim_end() == echo)
        .unwrap();
    let answer = lines
        .iter()
        .position(|line| line.contains("SEEDED-1223-ANSWER"))
        .expect("answer row");
    assert!(identity < row && row < answer, "{rows}");
    let raw = String::from_utf8_lossy(&strip_csi(&output)).into_owned();
    let echoed = raw.find(&echo).expect("prompt row in the raw stream");
    if let Some(working) = raw.find("Working") {
        assert!(echoed < working, "Working preceded the prompt row: {raw:?}");
    }
    let generations = stub.generations();
    assert_eq!(generations.len(), 1, "{generations:?}");
    assert_eq!(
        count_exact_strings(&generations[0]["messages"], prompt),
        1,
        "prompt submitted more than once"
    );
}
