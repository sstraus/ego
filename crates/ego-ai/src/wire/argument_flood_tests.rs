//! Scripted transport regression: the terminal call must not be needed to reject a flood.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use ego_core::generator::{
    port::AiEvent,
    types::{ErrorKind, StopReason},
};
use futures::{StreamExt, stream};

use super::{WireFormat, openai_responses::OpenAiResponses};
use crate::http::HttpResponse;

fn frame(value: serde_json::Value) -> Result<Bytes, crate::http::HttpError> {
    Ok(Bytes::from(format!("data: {value}\n\n")))
}

async fn decode_parts(parts: Vec<String>) -> (Vec<AiEvent>, usize) {
    let mut frames = vec![frame(serde_json::json!({
        "type": "response.output_item.added", "output_index": 0,
        "item": {"type": "function_call", "id": "item_1", "call_id": "call_1", "name": "edit", "arguments": ""}
    }))];
    for part in parts {
        frames.push(frame(serde_json::json!({"type": "response.function_call_arguments.delta", "item_id": "item_1", "output_index": 0, "delta": part})));
    }
    frames.push(frame(
        serde_json::json!({"type": "response.completed", "response": {"status": "completed"}}),
    ));
    let polled = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&polled);
    let body = stream::iter(frames)
        .inspect(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        })
        .boxed();
    let events: Vec<_> = OpenAiResponses
        .decode(
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body,
            }),
            None,
        )
        .collect()
        .await;

    (events, polled.load(Ordering::SeqCst))
}

#[tokio::test]
async fn streamed_argument_flood_stops_before_completion_and_preserves_valid_calls() {
    for (parts, flood) in [
        (
            vec!["{\"x\":".to_owned(), " ".repeat(1_024), "\t".repeat(1_024)],
            true,
        ),
        (
            vec![
                "{\"x\":\"".to_owned(),
                "ab".repeat(2_048),
                "ab".repeat(2_049),
            ],
            true,
        ),
        (
            vec!["{\"x\":".to_owned(), " ".repeat(2_047), "1}".to_owned()],
            false,
        ),
        (
            vec![
                "{\"text\":\"".to_owned(),
                (0..20_000)
                    .map(|i| char::from(b'a' + (i % 26) as u8))
                    .collect(),
                "\"}".to_owned(),
            ],
            false,
        ),
    ] {
        let args = parts.concat();
        let before_completion = parts.len() + 1;
        let (events, polled) = decode_parts(parts).await;
        if flood {
            assert_eq!(
                polled, before_completion,
                "must drop the transport before polling completion"
            );
            let calls: Vec<_> = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        AiEvent::ToolCall { .. } | AiEvent::ToolCallRejected { .. }
                    )
                })
                .collect();
            assert_eq!(
                calls,
                Vec::<&AiEvent>::new(),
                "no partial call reaches the journal or execution seam"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(
                        e,
                        AiEvent::Error {
                            kind: ErrorKind::Transient,
                            ..
                        }
                    ))
                    .count(),
                1
            );
            assert_eq!(events.last(), Some(&AiEvent::Stop(StopReason::Error)));
        } else {
            let calls: Vec<_> = events
                .into_iter()
                .filter(|e| matches!(e, AiEvent::ToolCall { .. }))
                .collect();
            assert_eq!(
                calls,
                vec![AiEvent::ToolCall {
                    call_id: "call_1".to_owned(),
                    name: "edit".to_owned(),
                    args
                }]
            );
        }
    }
    // One byte beyond a scan boundary puts the whitespace threshold just after
    // another boundary: the guard must stop within the next 1,024 bytes.
    let mut parts = vec![format!("{{\"x\":\"{}", "a".repeat(1_018)), "b".to_owned()];
    parts.extend(std::iter::repeat_n(" ".to_owned(), 4_096));
    let (events, polled) = decode_parts(parts).await;
    let whitespace_received = polled - 3; // call start, 1,024-byte prefix, then b
    assert_eq!(whitespace_received, 3_071);
    assert!(whitespace_received <= 2_048 + 1_024);
    assert_eq!(events.last(), Some(&AiEvent::Stop(StopReason::Error)));
    let calls: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                AiEvent::ToolCall { .. } | AiEvent::ToolCallRejected { .. }
            )
        })
        .collect();
    assert_eq!(calls, Vec::<&AiEvent>::new());
}

// Explicitly invoked only for a bounded, native release-profile measurement.
#[test]
#[ignore = "manual release-profile performance measurement"]
fn argument_guard_tiny_delta_benchmark() {
    use std::{
        hint::black_box,
        time::{Duration, Instant},
    };
    const BYTES: usize = 500_000;
    let body: String = (0..BYTES - 11)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    let args = format!("{{\"text\":\"{body}\"}}");
    assert_eq!(args.len(), BYTES);
    assert!(serde_json::from_str::<serde_json::Value>(&args).is_ok());

    // Keep even the pathological baseline measurement below one minute. If it
    // cannot finish, report an observed lower bound, never an extrapolated time.
    let start = Instant::now();
    let mut before_bytes = 0;
    for length in (4..=BYTES).step_by(4) {
        assert_eq!(
            ego_core::generator::call_args::degenerate_cause(black_box(&args[..length])),
            None
        );
        before_bytes = length;
        if start.elapsed() >= Duration::from_secs(40) {
            break;
        }
    }
    let before = start.elapsed();
    let mut scans = super::ArgumentScans::default();
    let start = Instant::now();
    for length in (4..=BYTES).step_by(4) {
        assert_eq!(
            scans.check("call", "edit", black_box(&args[..length])),
            None
        );
    }
    let after = start.elapsed();
    eprintln!(
        "argument_guard_500kb_4byte: before_ms={} before_bytes={before_bytes}/{BYTES} baseline_complete={} after_ms={} after_bytes={BYTES}/{BYTES}",
        before.as_millis(),
        before_bytes == BYTES,
        after.as_millis()
    );
}
