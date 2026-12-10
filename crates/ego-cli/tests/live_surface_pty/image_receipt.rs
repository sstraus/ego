use super::*;

// Catches: native clipboard image paths land as draft text, or header-rejected
// .png paths are swallowed as images instead of preserving the text fallback.
#[cfg(windows)]
#[test]
fn clipboard_image_path_is_staged_instead_of_landing_as_draft_text() {
    let mut paste_lock = native_paste::lock();
    let _paste_guard = paste_lock.write().expect("serialize native pasteboard");
    let mut paste = native_paste::TextPaste::new();
    let stub = Stub::start(Plan {
        tags_refusal: Some((
            200,
            serde_json::json!({
                "models": [{ "name": "qwen3", "capabilities": ["completion", "tools", "vision"] }]
            })
            .to_string(),
        )),
        ..Plan::default()
    });
    let ego = Ego::against(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--sandbox",
        "off",
        "--trust-workspace",
    ]);
    let invalid = ego.file("clipboard-text.png", "not an image header\n");
    let valid = ego.file("clipboard-image.png", "");
    std::fs::write(&valid, support::PNG_1X1).unwrap();
    let (session, mut input, reader) = PtySession::start(&ego, 32, 160, Some((32, 160)));
    let mut output = Vec::new();
    until_prompt_from(&reader, &mut output, 0);
    paste.paste(&mut input, "clipboard draft ");
    until_screen_has(&reader, &mut output, (32, 160), "> clipboard draft");
    paste.paste(
        &mut input,
        invalid.to_str().expect("UTF-8 text fixture path"),
    );
    until_screen_has(&reader, &mut output, (32, 160), invalid.to_str().unwrap());
    let start = output.len();
    paste.paste(
        &mut input,
        valid.to_str().expect("UTF-8 image fixture path"),
    );
    until_normalized(&reader, &mut output, start, "[image: clipboard-image.png]");
    settle_for_absence(&reader, &mut output);
    let mut screen = vt100::Parser::new(32, 160, 0);
    screen.process(&output);
    let visible = screen.screen().contents();
    assert!(visible.contains("clipboard draft "), "{visible:?}");
    assert!(visible.contains(invalid.to_str().unwrap()), "{visible:?}");
    assert!(!visible.contains(valid.to_str().unwrap()), "{visible:?}");
    assert_eq!(
        visible.matches("[image: clipboard-image.png]").count(),
        1,
        "{visible:?}"
    );
    assert!(
        !visible.contains("[image: clipboard-text.png]"),
        "{visible:?}"
    );
    assert!(
        stub.generations().is_empty(),
        "pasting must not submit a turn"
    );
    // The draft retains paste provenance, so a typed slash is still text.
    // End the editor explicitly rather than submitting a pasted-origin /quit.
    input.write_all(b"\x15\x04").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    assert!(
        stub.generations().is_empty(),
        "cleanup must not submit the draft"
    );
}

// Catches: a sent image is invisible after the draft chip disappears or after session replay.
#[test]
fn submitted_image_is_named_in_live_and_resumed_transcripts() {
    for count in [1, 2] {
        submitted_images(count);
    }
}

fn submitted_images(count: usize) {
    #[cfg(windows)]
    let mut paste_lock = native_paste::lock();
    #[cfg(windows)]
    let _paste_guard = paste_lock.write().expect("serialize native pasteboard");
    #[cfg(windows)]
    let mut paste = native_paste::TextPaste::new();
    let stub = Stub::start(Plan {
        completions: vec![Reply::Sse(text("IMAGE-756-ANSWER"))],
        tags_refusal: Some((
            200,
            serde_json::json!({
                "models": [{ "name": "qwen3", "capabilities": ["completion", "tools", "vision"] }]
            })
            .to_string(),
        )),
        ..Plan::default()
    });
    let places = support::Places::new();
    let path = places.file("visible-756.png", "");
    std::fs::write(&path, support::PNG_1X1).unwrap();
    let ego = places.ego(&stub).conversing().args([
        "--model",
        "ollama/qwen3",
        "--session-id",
        support::FIXTURE_SESSION_ID,
        "--sandbox",
        "off",
        "--trust-workspace",
    ]);
    let (session, mut input, reader) = PtySession::start(&ego, 32, 160, Some((32, 160)));
    let mut output = Vec::new();
    until_prompt_from(&reader, &mut output, 0);
    input.write_all(b"describe the image").unwrap();
    input.flush().unwrap();
    for _ in 0..count {
        let paste_start = if cfg!(windows) { output.len() } else { 0 };
        #[cfg(windows)]
        paste.paste(&mut input, path.to_str().expect("UTF-8 image fixture path"));
        #[cfg(not(windows))]
        input
            .write_all(format!("\x1b[200~{}\x1b[201~", path.display()).as_bytes())
            .unwrap();
        input.flush().unwrap();
        until_normalized(
            &reader,
            &mut output,
            paste_start,
            "[image: visible-756.png]",
        );
    }
    let start = output.len();
    input.write_all(b"\r").unwrap();
    input.flush().unwrap();
    until_normalized(&reader, &mut output, start, "IMAGE-756-ANSWER");
    until_prompt_from(&reader, &mut output, start);
    let live = normalized(&output[start..]);
    let marker = if count == 1 {
        "1 image attached"
    } else {
        "2 images attached"
    };
    assert!(live.contains(marker), "{live}");
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    let journal = std::fs::read_to_string(
        places
            .home_path()
            .join("sessions")
            .join(support::FIXTURE_SESSION_ID)
            .join("events.jsonl"),
    )
    .unwrap();
    let prompt = journal
        .lines()
        .filter_map(|row| serde_json::from_str::<serde_json::Value>(row).ok())
        .find(|row| row["payload"]["event"]["kind"]["kind"] == "UserPrompt")
        .unwrap();
    assert_eq!(
        prompt["payload"]["event"]["kind"]["images"]
            .as_array()
            .unwrap()
            .len(),
        count
    );
    assert_eq!(stub.generations().len(), 1);

    let resume = places
        .ego(&stub)
        .subcommand("resume")
        .arg(support::FIXTURE_SESSION_ID)
        .args([
            "--model",
            "ollama/qwen3",
            "--sandbox",
            "off",
            "--trust-workspace",
        ]);
    let (session, mut input, reader) = PtySession::start(&resume, 32, 160, Some((32, 160)));
    let mut output = Vec::new();
    until_prompt_from(&reader, &mut output, 0);
    settle_for_absence(&reader, &mut output);
    let replayed = normalized(&output);
    assert!(replayed.contains("describe the image"), "{replayed}");
    assert!(replayed.contains(marker), "{replayed}");
    input.write_all(b"/quit\r").unwrap();
    input.flush().unwrap();
    assert!(session.quit(input).success());
    assert_eq!(
        stub.generations().len(),
        1,
        "replay must not send a new turn"
    );
}
