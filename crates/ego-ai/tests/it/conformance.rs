//! What "and similar" means, as four checks a provider either passes or does
//! not.
//!
//! `ARCHITECTURE.md`.
//! The rule it encodes is Boss's: **no compatibility declared by commercial
//! similarity.** A vendor's `openai-compatible` badge is not evidence, a URL
//! ending in `/v1/chat/completions` is not evidence. A provider must pass
//! these checks to qualify.
//!
//! # Parameterised over providers, not over code paths
//!
//! Every profile gets its own fixtures even where several select the same
//! adapter, and that is what makes them non-redundant rather than copies of
//! one test: **a fixture is evidence about a provider's bytes, not about ego's
//! code.** Two providers on one mapping are two claims, and only one of them
//! can turn out false.
//!
//! # The four here, and the fifth that cannot be here
//!
//! 1. **Request** — the built `HttpRequest` matches the committed golden,
//!    compared as JSON so key order is not pinned, with header *names*
//!    asserted and values asserted absent.
//! 2. **Stream** — exactly one `Stop`, and it is last; the tool transcript
//!    yields a call with a non-empty id, a name, and arguments equal to the
//!    concatenation of the streamed fragments, ending `Stop(ToolUse)`.
//! 3. **Error** — a non-200 body yields `DeliveryObserved(PossiblySent)`, an
//!    `Error` carrying what the provider said, and `Stop(Error)`.
//! 4. **Usage** — exactly one `AiEvent::Usage`, and its parts partition the
//!    provider's totals rather than double-counting the cache.
//!
//! The fifth — that the provider *accepts* the body check 1 pinned — cannot
//! be made offline at all, because a fixture is a recording of a provider that
//! already agreed. It is `crates/ego-cli/tests/it/smoke.rs`, which is also what
//! writes these files.
//!
//! # A provider that passes four of five is not "similar enough"
//!
//! It is a candidate, and a candidate is not runnable: no row, so `--model`
//! cannot select it. There is no partial membership, no
//! `openai_completions_but_…` adapter id, and **no feature bit on the row that
//! a decoder consults** — that last one is the per-provider branch under a new
//! name. Which check fails decides what the candidate needs: 2, 3 or 4 is a
//! decode difference and means its own adapter; 1 or 5 is a request difference
//! and means a model fact, a profile header, or its own adapter, depending on
//! what was rejected.

use ego_ai::http::{HttpError, HttpResponse};
use ego_ai::provider::{CredentialStrategy, ProviderRow};
use ego_ai::wire::provider_cost::{OPENROUTER_COST_FIELD, XAI_COST_FIELD};
use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::generator::port::AiEvent;
use ego_core::generator::types::StopReason;
use ego_core::permit::HttpHeader;
use ego_core::state::Usage;
use futures::StreamExt;

use crate::profiles;
use profiles::{
    ALL, Profile, Provenance, SECRET, SUBSCRIPTION, built_canonical, read, request_fixture, write,
};

/// Rewrites the request fixtures from what the mappings build.
///
/// Check 1 needs no provider — the body is a pure function of the request —
/// so its fixture can be regenerated offline, and a profile with no live
/// server is not stuck without one. The other three families come off a wire
/// and only `crates/ego-cli/tests/it/smoke.rs` can write them.
const RECORD: &str = "EGO_CONFORMANCE_RECORD";

/// The events this profile's mapping produces for one response.
async fn decode(
    profile: &Profile,
    row: &ProviderRow,
    status: u16,
    body: &str,
    content_type: &str,
) -> Vec<AiEvent> {
    // Chunked small, so a decoder that assumed a frame arrives whole fails
    // here rather than against a real socket.
    let chunks: Vec<Result<bytes::Bytes, HttpError>> = body
        .as_bytes()
        .chunks(7)
        .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
        .collect();
    profile
        .wire
        .decode(
            Ok(HttpResponse {
                status,
                headers: vec![
                    HttpHeader::new("content-type", content_type.as_bytes().to_vec())
                        .expect("header"),
                ],
                body: Box::pin(futures::stream::iter(chunks)),
            }),
            row.cost.clone(),
        )
        .collect()
        .await
}

async fn stream_events(profile: &Profile, name: &str) -> Vec<AiEvent> {
    let row = (profile.row)();
    let transcript = read(profile, "stream", name);
    decode(profile, &row, 200, &transcript, "text/event-stream").await
}

fn stops(events: &[AiEvent]) -> Vec<StopReason> {
    events
        .iter()
        .filter_map(|event| match event {
            AiEvent::Stop(reason) => Some(*reason),
            _ => None,
        })
        .collect()
}

fn usages(events: &[AiEvent]) -> Vec<Usage> {
    events
        .iter()
        .filter_map(|event| match event {
            AiEvent::Usage(usage) => Some(*usage),
            _ => None,
        })
        .collect()
}

/// The provider's usage object, whether its terminal event carries usage at
/// the event root or inside a Responses `response` object.
///
/// This is a wire-shape distinction, not a provider distinction: Chat
/// Completions and Messages use the first location, while Responses uses the
/// second. Keeping both spellings here lets usage fixtures remain raw events
/// instead of translating Responses into a compatibility-shaped Chat chunk.
fn stated_usage(document: &serde_json::Value) -> &serde_json::Value {
    document
        .get("usage")
        .filter(|usage| !usage.is_null())
        .or_else(|| {
            document
                .pointer("/response/usage")
                .filter(|usage| !usage.is_null())
        })
        .unwrap_or_else(|| panic!("a usage fixture carries no usage object: {document}"))
}

// --- check 1: request ---

/// The request each profile builds is the one its fixture pins, and it carries
/// no credential into the fixture.
///
/// Compared as JSON rather than as text, so a serialiser that reorders keys is
/// not a failing test — the contract is the document, not the byte order
/// (`tests/openai_completions.rs:20-27` makes the same choice for the same
/// reason).
#[tokio::test]
async fn check_1_the_request_each_profile_builds_is_the_one_it_committed() {
    for profile in ALL {
        let row = (profile.row)();
        let document = request_fixture(&built_canonical(profile));

        if std::env::var(RECORD).as_deref() == Ok("1") {
            write(profile, "request", "canonical.json", &document);
            continue;
        }

        let committed = read(profile, "request", "canonical.json");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&document)
                .expect("a document this test assembled"),
            serde_json::from_str::<serde_json::Value>(&committed)
                .expect("a committed fixture is JSON"),
            "{} builds a different request from the one it committed",
            profile.id
        );

        // The header the credential became is named in the fixture, and its
        // value is not. Both halves matter: without the first, a profile that
        // stopped sending its credential would pass; without the second, a
        // recording could carry a live key into the repository.
        //
        // Matched exhaustively rather than tested with `matches!`. A strategy
        // this arm does not know is a compile error, which is the point: the
        // shape it replaced asserted nothing at all for any strategy that was
        // not `BearerFromEnv`, so the first row to authenticate under its own
        // header name — Anthropic's `x-api-key` — would have been waved
        // through by a check that reads as though it covered it.
        let names = match &row.credential {
            CredentialStrategy::None => None,
            CredentialStrategy::BearerFromEnv { .. } | CredentialStrategy::BedrockSigv4 { .. } => {
                Some("authorization")
            }
            CredentialStrategy::HeaderFromEnv { header, .. } => Some(header.as_str()),
            CredentialStrategy::OAuth { .. }
            | CredentialStrategy::OAuthOrEnv { .. }
            | CredentialStrategy::GoogleCloud { .. } => Some("authorization"),
            CredentialStrategy::Anthropic { .. } => Some("x-api-key"),
        };
        if let Some(header) = names {
            assert!(
                committed.contains(header),
                "{} authenticates under {header} and its request fixture names \
                 no such header",
                profile.id
            );
        }
        assert!(
            !committed.contains(SECRET),
            "{}'s request fixture contains a credential value",
            profile.id
        );
    }
}

/// Subscription profiles carry both forms of a streamed failure: an explicit
/// in-band error envelope and a terminal provider event. Both must finish once
/// as an error, after preserving an error event.
#[tokio::test]
async fn check_3_subscription_stream_errors_are_terminal_once() {
    for profile in SUBSCRIPTION {
        let row = (profile.row)();
        for name in ["in_band.sse", "terminal.sse"] {
            let transcript = read(profile, "stream-error", name);
            let events = decode(profile, &row, 200, &transcript, "text/event-stream").await;
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, AiEvent::Error { .. })),
                "{} produced no error for {name}: {events:?}",
                profile.id
            );
            assert_eq!(
                stops(&events),
                vec![StopReason::Error],
                "{} did not terminate {name} exactly once as an error: {events:?}",
                profile.id
            );
            assert!(
                matches!(events.last(), Some(AiEvent::Stop(StopReason::Error))),
                "{} put something after {name}'s terminal error: {events:?}",
                profile.id
            );
        }
    }
}

// --- check 2: stream ---

/// Every profile's plain transcript terminates exactly once, at the end.
///
/// Exactly once *and last*, because `AttemptStream` keeps only the first
/// terminal frame — so a second `Stop` is invisible downstream and a fixture
/// that produced one would look perfectly healthy while hiding whatever came
/// after it.
#[tokio::test]
async fn check_2_a_plain_transcript_stops_exactly_once_and_last() {
    for profile in ALL {
        let events = stream_events(profile, "text.sse").await;
        assert_eq!(
            stops(&events).len(),
            1,
            "{} does not terminate exactly once: {events:?}",
            profile.id
        );
        assert!(
            matches!(events.last(), Some(AiEvent::Stop(_))),
            "{} put something after its terminal frame: {events:?}",
            profile.id
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AiEvent::TextDelta { .. })),
            "{}'s plain transcript produced no text at all",
            profile.id
        );
    }
}

/// Every call in a profile's tool transcript arrives whole, and the turn ends
/// saying so.
///
/// The arguments are the part with a real failure mode: providers stream them
/// as JSON fragments, and assembling those is the mapping's job — a decoder
/// that emitted the first fragment would produce a `ToolCall` that looks
/// present and is unparseable.
///
/// **At least one call, not exactly one.** A profile that emits two
/// interleaved calls — fragments of the second arriving between fragments of
/// the first, which is what OpenAI's transcript here holds — is harder
/// evidence for the same claim, and a count of one would reject it for being
/// too demanding a test.
///
/// Ending as `ToolUse` is what proves the call was not *truncated*. A ceiling
/// that cut the arguments mid-object terminates `Length` and leaves arguments
/// that may still happen to parse, so the stop reason is the only thing that
/// separates "the provider finished asking" from "we stopped it mid-sentence".
#[tokio::test]
async fn check_2_a_tool_transcript_delivers_whole_calls() {
    for profile in ALL {
        let events = stream_events(profile, "tool_calls.sse").await;
        let calls: Vec<(&str, &str, &str)> = events
            .iter()
            .filter_map(|event| match event {
                AiEvent::ToolCall {
                    call_id,
                    name,
                    args,
                } => Some((call_id.as_str(), name.as_str(), args.as_str())),
                _ => None,
            })
            .collect();
        assert!(
            !calls.is_empty(),
            "{}'s tool transcript produced no call at all: {events:?}",
            profile.id
        );
        for (call_id, name, args) in &calls {
            assert!(!call_id.is_empty(), "{}: a call with no id", profile.id);
            assert!(!name.is_empty(), "{}: a call with no name", profile.id);
            serde_json::from_str::<serde_json::Value>(args).unwrap_or_else(|err| {
                panic!(
                    "{}: the assembled arguments of {name} are not JSON ({err}): {args}",
                    profile.id
                )
            });
        }
        assert_eq!(
            stops(&events),
            vec![StopReason::ToolUse],
            "{} did not end its tool-calling turn as a tool call",
            profile.id
        );
    }
}

// --- check 3: error ---

/// A non-200 becomes the three events `wire::failed` exists to keep to one
/// spelling, carrying what the provider said.
///
/// `PossiblySent` and not `DefinitelyUnsent`: a status line at all proves the
/// request arrived, and reading a refusal as "nothing was sent" would licence
/// a retry of a request the provider already has.
#[tokio::test]
async fn check_3_a_refusal_is_three_events_and_repeats_the_provider() {
    for profile in ALL {
        let row = (profile.row)();
        for (name, body) in profiles::family(profile, "error") {
            let status: u16 = name
                .trim_end_matches(".json")
                .parse()
                .unwrap_or_else(|err| panic!("{}: {name} is not a status ({err})", profile.id));
            let events = decode(profile, &row, status, &body, "application/json").await;

            assert_eq!(
                events.first(),
                Some(&AiEvent::DeliveryObserved(DeliveryCertainty::PossiblySent)),
                "{} did not report the request as sent for {name}: {events:?}",
                profile.id
            );
            let message = events
                .iter()
                .find_map(|event| match event {
                    AiEvent::Error { message, .. } => Some(message.as_str()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    panic!("{} reported no error for {name}: {events:?}", profile.id)
                });
            // What the provider said, not a sentence this build invented. The
            // fixture's own prose is the only thing that can prove it was
            // carried rather than replaced.
            let said = provider_message(profile, &body);
            assert!(
                message.contains(&said),
                "{} dropped what the provider said for {name}: {message:?} does not contain {said:?}",
                profile.id
            );
            assert_eq!(
                stops(&events),
                vec![StopReason::Error],
                "{} did not end {name} as an error",
                profile.id
            );
        }
    }
}

/// The sentence inside a provider's error envelope, wherever that provider
/// keeps it.
///
/// **They do not all keep it in the same place**, and an earlier version of
/// this helper assumed they did. OpenAI, Ollama and OpenRouter wrap it as
/// `{"error": {"message": …}}`; xAI publishes no error-body schema at all and
/// answers with a flatter `{"code": …, "error": "…"}`. Hard-coding the nested
/// path would have made this check silently unfalsifiable for xAI — it would
/// panic on the fixture, or worse, be quietly relaxed until it passed.
///
/// The mapping recognizes nested and flat typed error messages, without
/// relaying their surrounding bodies. This independent fixture path verifies
/// that the provider's diagnostic sentence survives that projection.
fn provider_message(profile: &Profile, body: &str) -> String {
    let document: serde_json::Value = serde_json::from_str(body).expect("an error fixture is JSON");
    error_message_at(&document, profile.error_message_at)
        .unwrap_or_else(|| {
            panic!(
                "{}'s error fixture carries no message at {:?}: {body}",
                profile.id, profile.error_message_at
            )
        })
        .to_string()
}

/// Read object keys and decimal array indexes without accepting a different diagnostic.
fn error_message_at<'a>(document: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut at = document;
    for key in path {
        at = match at {
            serde_json::Value::Object(fields) => fields.get(*key)?,
            serde_json::Value::Array(items)
                if !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                items.get(key.parse::<usize>().ok()?)?
            }
            _ => return None,
        };
    }
    at.as_str()
}

// Catches: array segments lose native diagnostics, or numeric object keys become indexes.
#[test]
fn provider_error_messages_follow_object_and_array_paths() {
    let body = serde_json::json!({
        "error": {"message": "nested refusal"},
        "0": {"msg": "numeric object key"},
        "detail": [{"msg": "first validation"}, {"msg": "second validation"}],
        "matrix": [["nested array value"]],
        "flat": "flat refusal"
    })
    .to_string();
    let mut failures = Vec::new();
    for (path, expected) in [
        (&["error", "message"][..], "nested refusal"),
        (&["0", "msg"][..], "numeric object key"),
        (&["detail", "0", "msg"][..], "first validation"),
        (&["detail", "1", "msg"][..], "second validation"),
        (&["matrix", "0", "0"][..], "nested array value"),
        (&["flat"][..], "flat refusal"),
    ] {
        let profile = Profile {
            error_message_at: path,
            ..profiles::OPENAI
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            provider_message(&profile, &body)
        }));
        match result {
            Ok(actual) if actual == expected => {}
            other => failures.push(format!("{path:?}: expected {expected:?}, got {other:?}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// Catches: malformed paths return another message/raw JSON or bypass the profile refusal.
#[test]
fn invalid_error_paths_preserve_the_profile_diagnostic_refusal() {
    let body = r#"{"detail":[{"msg":"only validation"}],"null":null,"count":7}"#;
    let mut failures = Vec::new();
    for path in [
        &["missing"][..],
        &["detail", "0", "missing"][..],
        &["detail", "1", "msg"][..],
        &["detail", "-1", "msg"][..],
        &["detail", "+0", "msg"][..],
        &["detail", "", "msg"][..],
        &["detail", "NaN", "msg"][..],
        &["detail", "0x0", "msg"][..],
        &["detail", "99999999999999999999999999999999999999", "msg"][..],
        &["detail", "0", "msg", "child"][..],
        &["detail", "0"][..],
        &["null"][..],
        &["null", "msg"][..],
        &["count"][..],
    ] {
        let profile = Profile {
            error_message_at: path,
            ..profiles::OPENAI
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            provider_message(&profile, body)
        }));
        let expected = format!("openai's error fixture carries no message at {path:?}: {body}");
        match result {
            Err(payload) => {
                let actual = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied());
                if actual != Some(expected.as_str()) {
                    failures.push(format!("{path:?}: wrong refusal {actual:?}"));
                }
            }
            Ok(actual) => failures.push(format!("{path:?}: unexpectedly returned {actual:?}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// --- check 4: usage ---

/// Each profile reports its usage exactly once, and the parts partition the
/// total rather than double-counting the cache.
///
/// This is the non-obvious one, and two codebases derived it independently:
/// the wires disagree about whether the prompt figure *includes* the cached
/// tokens. `Usage`'s four input fields are disjoint, so a mapping over an
/// inclusive wire must subtract and one over an exclusive wire must not — and
/// getting it backwards is a silent factor-of-two in the bill, in whichever
/// direction nobody checked.
#[tokio::test]
async fn check_4_usage_is_reported_once_and_partitions_the_total() {
    for profile in ALL {
        for name in ["text.sse", "tool_calls.sse"] {
            let events = stream_events(profile, name).await;
            let reported = usages(&events);
            let usage = match reported.as_slice() {
                [one] => one,
                other => panic!(
                    "{} reported usage {} times for {name}: {other:?}",
                    profile.id,
                    other.len()
                ),
            };
            let total = read(profile, "usage", &usage_fixture_name(name));
            let stated: serde_json::Value =
                serde_json::from_str(&total).expect("a usage fixture is JSON");
            let stated = stated_usage(&stated);

            let prompt = stated["prompt_tokens"]
                .as_u64()
                .or_else(|| stated["input_tokens"].as_u64())
                .unwrap_or_else(|| panic!("{}: {name} states no prompt total", profile.id));
            let completion = stated["completion_tokens"]
                .as_u64()
                .or_else(|| stated["output_tokens"].as_u64())
                .unwrap_or_else(|| panic!("{}: {name} states no completion total", profile.id));

            assert_eq!(
                usage.uncached_input_tokens
                    + usage.cache_read_tokens
                    + usage.cache_write_tokens
                    + usage.cache_write_extended_tokens,
                prompt,
                "{}'s input parts do not add up to the {name} prompt total",
                profile.id
            );
            assert_eq!(
                usage.output_tokens, completion,
                "{} reported a different output total for {name}",
                profile.id
            );
        }
    }
}

/// The usage fixture belonging to one transcript.
///
/// `text.sse` → `text.0.json`, which is
/// `crates/ego-cli/tests/it/smoke.rs`'s naming: the family is indexed because more
/// than one report per stream is legal.
fn usage_fixture_name(transcript: &str) -> String {
    format!("{}.0.json", transcript.trim_end_matches(".sse"))
}

/// Every field of a provider's `usage` object that is a *charge*.
///
/// Derived from the decoders' own published constants rather than respelled,
/// so a decoder that moved to a different field cannot leave this list behind
/// asserting the old one. The leaf is taken because the constants name the
/// path from the response root and a fixture's `usage` object is already at
/// the parent.
fn cost_fields() -> Vec<&'static str> {
    [XAI_COST_FIELD, OPENROUTER_COST_FIELD]
        .into_iter()
        .map(|field| field.rsplit('.').next().expect("a non-empty path"))
        .collect()
}

/// A row that says the provider states a charge is a row that reads the charge
/// its own transcripts carry — and a row that says it does not is a row whose
/// transcripts carry none.
///
/// **Anchored to the bytes, not to the row.** An earlier version asked only
/// whether a `cost: None` row emitted no `ProviderCost`, which is vacuously
/// true: deleting the decoder deletes both the claim and the only thing that
/// could contradict it, and the check passed a row that had stopped reading a
/// figure its fixtures still contained. The question has to start from the
/// fixture — *does this provider state a charge?* — and only then ask what the
/// row does about it.
///
/// That matters because `cost: None` is not "we have not got round to it": it
/// is the row asserting no figure will arrive, which is what makes
/// `UnknownCost::ProviderReportedCostMissing` mean anything on the rows that
/// carry a decoder.
///
/// This is the fifth thing a fixture can be evidence about, and it belongs
/// beside check 4 rather than in `provider_cost.rs`: that file proves the
/// decoders against handcrafted `usage` objects, and this proves the *row's
/// own claim* against the same bytes every other check reads.
#[tokio::test]
async fn a_rows_cost_claim_is_what_its_transcripts_carry() {
    for profile in ALL {
        let row = (profile.row)();
        for name in ["text.sse", "tool_calls.sse"] {
            let stated: serde_json::Value =
                serde_json::from_str(&read(profile, "usage", &usage_fixture_name(name)))
                    .expect("a usage fixture is JSON");
            let usage = stated_usage(&stated);
            let carried: Vec<&str> = cost_fields()
                .into_iter()
                .filter(|field| !usage[field].is_null())
                .collect();

            let events = stream_events(profile, name).await;
            let reported: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    AiEvent::ProviderCost { cost } => Some(cost),
                    _ => None,
                })
                .collect();

            if carried.is_empty() {
                assert!(
                    row.cost.is_none(),
                    "{} carries a decoder for {:?} and its {name} states no charge at all",
                    profile.id,
                    row.cost.as_ref().map(|cost| cost.revision().field.clone())
                );
                assert!(
                    reported.is_empty(),
                    "{} states no charge in {name} and reported {reported:?}",
                    profile.id
                );
                continue;
            }

            let decoder = row.cost.as_ref().unwrap_or_else(|| {
                panic!(
                    "{}'s {name} states a charge in {carried:?} and its row reads none",
                    profile.id
                )
            });
            assert!(
                carried.contains(
                    &decoder
                        .revision()
                        .field
                        .rsplit('.')
                        .next()
                        .expect("a non-empty path")
                ),
                "{} reads {} and its {name} states {carried:?}",
                profile.id,
                decoder.revision().field
            );
            assert_eq!(
                reported.len(),
                1,
                "{} reads {} and its {name} produced {} costs",
                profile.id,
                decoder.revision().field,
                reported.len()
            );
        }
    }
}

// --- the suite's own guard ---

/// Every profile has all four families, with something in each.
///
/// The four checks above iterate over what they find, so a family that was
/// never recorded makes them assert nothing and pass. This is the test that
/// notices — the same reason `tests/near_side.rs` checks that the files it
/// greps exist.
#[test]
fn every_profile_has_all_four_families() {
    for profile in ALL {
        for family in ["request", "stream", "error", "usage"] {
            let found = profiles::family(profile, family);
            assert!(
                !found.is_empty(),
                "{} has no {family} fixtures; membership is not partial",
                profile.id
            );
        }
        // Named rather than counted, because check 2 asks two different
        // questions of two different transcripts and a profile with two copies
        // of one of them would satisfy a count.
        let streams: Vec<String> = profiles::family(profile, "stream")
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(
            streams.contains(&"text.sse".to_string())
                && streams.contains(&"tool_calls.sse".to_string()),
            "{} is missing a stream fixture: {streams:?}",
            profile.id
        );
    }

    let ids: Vec<&str> = SUBSCRIPTION.iter().map(|profile| profile.id).collect();
    assert_eq!(
        ids,
        [
            "openai-codex",
            "github-copilot",
            "xai-oauth",
            "minimax-oauth",
            "nous",
        ],
        "the seven advertised subscription rows and their conformance profiles drifted"
    );
    for profile in SUBSCRIPTION {
        let errors: Vec<String> = profiles::family(profile, "stream-error")
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            errors,
            ["in_band.sse", "terminal.sse"],
            "{} does not carry the complete streamed-error matrix",
            profile.id
        );
    }
}

/// Every transcript states where it came from, and states the same thing its
/// profile does.
///
/// The distinction the suite rests on is live `Recorded` evidence versus
/// `VendorSchemaDerived` or `CapturedClientDerived` offline evidence, and until
/// here it lived only in the table: a hand-assembled transcript dropped into a
/// recorded profile's directory would be read as evidence about a live server
/// by every check above, silently. SSE reserves a line beginning `:` for
/// comments, so the claim travels inside the evidence and moves with the file
/// — which a README beside it would not.
///
/// Only the stream family, because only SSE has a comment syntax. JSON has
/// none, so a request, error or usage fixture's provenance is the profile's
/// and there is nowhere in the file to repeat it.
#[test]
fn every_transcript_says_where_it_came_from() {
    for profile in ALL {
        let expected = match profile.provenance {
            Provenance::Recorded => ": recorded from ",
            Provenance::VendorSchemaDerived => ": schema-derived from ",
            Provenance::CapturedClientDerived => ": captured-client-derived from ",
        };
        for family in ["stream", "stream-error"] {
            if family == "stream-error" && !profile.subscription {
                continue;
            }
            for (name, body) in profiles::family(profile, family) {
                let first = body.lines().next().unwrap_or_default();
                assert!(
                    first.starts_with(expected),
                    "{}/{family}/{name} is declared {:?} and opens {first:?}; a transcript must \
                     state its provenance in its first line",
                    profile.id,
                    profile.provenance
                );
                if profile.provenance == Provenance::CapturedClientDerived {
                    assert!(
                        first.contains(profile.source),
                        "{}/{family}/{name} does not pin its source SHA/date: {first:?}",
                        profile.id
                    );
                }
            }
        }
    }
}

// N4 inputs: the recorded Messages summary and documented Responses removals.
// Missing/null/empty/malformed arrays, unrelated transformations and allowed
// mismatches must not be reported as drops; multiple removals make one notice.
#[tokio::test]
async fn reasoning_drop_notices_decode_reported_removals_only() {
    use ego_ai::wire::{
        WireFormat, anthropic_messages::AnthropicMessages,
        openai_codex_responses::OpenAiCodexResponses, openai_responses::OpenAiResponses,
        partner_messages,
    };
    use serde_json::{Value, json};
    let recorded: Value =
        serde_json::from_str(include_str!("../fixtures/anthropic-prefix-binding.json")).unwrap();
    let documented: Value =
        serde_json::from_str(include_str!("../fixtures/responses-reasoning-dropped.json")).unwrap();
    let entries = recorded["response_summary"]["arrays"][0]["entries"].clone();
    let messages: [&dyn WireFormat; 3] = [
        &AnthropicMessages,
        &partner_messages::VERTEX,
        &partner_messages::BEDROCK,
    ];
    let responses: [&dyn WireFormat; 2] = [&OpenAiResponses, &OpenAiCodexResponses];
    for (wires, transformations, expected, message_shape) in [
        (
            messages.as_slice(),
            entries,
            vec![(1, "reason not reported")],
            true,
        ),
        (
            responses.as_slice(),
            documented["response"]["input_transformations"].clone(),
            vec![(2, "model_mismatch, prefix_mismatch")],
            false,
        ),
    ] {
        let unrelated = if message_shape {
            json!([{"type":"thinking_mismatch_allowed","reason":"prefix_binding_mismatch"}, {"type":"unknown"}])
        } else {
            json!([{"type":"reasoning","action":"kept","reason":"prefix_mismatch"}, {"type":"message","action":"removed"}])
        };
        for (transformations, expected) in [
            (transformations, expected),
            (Value::Null, vec![]),
            (json!([]), vec![]),
            (json!("bad array"), vec![]),
            (unrelated, vec![]),
        ] {
            for wire in wires {
                let mut response = if message_shape {
                    json!({})
                } else {
                    json!({"status":"completed"})
                };
                if !transformations.is_null() {
                    response["input_transformations"] = transformations.clone();
                }
                let body = if message_shape {
                    format!(
                        "data: {}\n\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}}}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n",
                        json!({"type":"message_start","message":response})
                    )
                } else {
                    format!(
                        "data: {}\n\n",
                        json!({"type":"response.completed","response":response})
                    )
                };
                let events: Vec<_> = wire
                    .decode(
                        Ok(HttpResponse {
                            status: 200,
                            headers: vec![],
                            body: Box::pin(futures::stream::iter(
                                body.as_bytes()
                                    .chunks(7)
                                    .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
                                    .collect::<Vec<_>>(),
                            )),
                        }),
                        None,
                    )
                    .collect()
                    .await;
                let drops: Vec<_> = events
                    .iter()
                    .filter_map(|event| match event {
                        AiEvent::ReasoningDropped { count, reason } => {
                            Some((*count, reason.as_str()))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(drops, expected, "{wire:?}: {events:?}");
                assert_eq!(stops(&events), vec![StopReason::Stop], "{wire:?}");
                if let Some((count, reason)) = drops.first() {
                    let text = ego_core::public::reasoning_dropped_message(*count, reason);
                    assert_eq!(
                        text,
                        if message_shape {
                            "Provider dropped 1 reasoning block (reason not reported)."
                        } else {
                            "Provider dropped 2 reasoning blocks (model_mismatch, prefix_mismatch)."
                        }
                    );
                }
            }
        }
    }
}

/// Catches: a drop after a model or account switch reported as an
/// "unrecognized reason", although the provider documents both reasons.
/// Reasons from the provider's thinking-block binding page, read 2026-12-25:
/// https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/fix-bound-to-a-different-conversation#input-transformations
#[tokio::test]
async fn a_messages_reasoning_drop_names_every_documented_reason() {
    use ego_ai::wire::{WireFormat, anthropic_messages::AnthropicMessages};
    for reason in [
        "prefix_binding_mismatch",
        "model_binding_mismatch",
        "organization_binding_mismatch",
    ] {
        let start = serde_json::json!({"type": "message_start", "message": {
            "input_transformations": [
                {"type": "thinking_dropped", "path": "messages.1.content.0", "reason": reason}
            ]
        }});
        let events: Vec<_> = AnthropicMessages
            .decode(
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![],
                    body: Box::pin(futures::stream::iter([Ok(bytes::Bytes::from(format!(
                        "data: {start}\n\ndata: {{\"type\":\"message_stop\"}}\n\n"
                    )))])),
                }),
                None,
            )
            .collect()
            .await;
        let drops: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AiEvent::ReasoningDropped { count, reason } => Some((*count, reason.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(drops, vec![(1, reason)], "{events:?}");
    }
}

// Catches: absent effort-selection data refuses a default request before the wire.
#[test]
fn openrouter_row_without_effort_data_accepts_default_request() {
    use ego_ai::catalogue::{Catalogue, ModelSlug};
    use ego_ai::wire::RequestTarget;
    use ego_core::generator::types::{GenRequest, ThinkingLevel};
    use futures::executor::block_on;

    let catalogue = Catalogue::new([ProviderRow::openrouter_default()]);
    let (http, _) = crate::support::server([(
        200,
        include_str!("../fixtures/openrouter/no-effort-selection.json"),
    )]);
    let source: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/openrouter/no-effort-selection.json"
    ))
    .unwrap();
    for row in source["data"].as_array().unwrap() {
        let id = row["id"].as_str().unwrap();
        let resolved = block_on(catalogue.resolve(
            &ModelSlug::parse(&format!("openrouter/{id}")).unwrap(),
            &http,
            &crate::support::credential(),
        ))
        .unwrap();
        let selected = resolved
            .capabilities
            .resolve_reasoning_effort(None)
            .unwrap();
        assert_eq!(selected.as_str(), "provider_default");
        assert!(
            resolved
                .capabilities
                .resolve_reasoning_effort(Some(ThinkingLevel::High))
                .is_err()
        );
        let req: GenRequest = serde_json::from_value(serde_json::json!({
            "model":id,"messages":[{"role":"user","content":[{"type":"text","text":"say ok"}]}],
            "tools":[],"thinking":selected,"max_output_tokens":64,"parallel_tool_calls":false
        }))
        .unwrap();
        assert_eq!(resolved.capabilities.request_gaps(&req), vec![]);
        let target = RequestTarget::new(resolved.row.base(), &[]);
        let request = resolved.wire.build_request(&target, &req).unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(
            (body.get("reasoning_effort"), body.get("reasoning")),
            (None, None)
        );
    }
}

// Catches: omitted and null effort lists are conflated, or existing rows change policy.
#[test]
fn openrouter_effort_presence_preserves_listed_and_off_only_rows() {
    use ego_ai::catalogue::{Catalogue, ModelSlug};
    use ego_core::generator::capabilities::ReasoningEffortSupport;
    use ego_core::generator::types::ThinkingLevel;
    use futures::executor::block_on;

    let source: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/openrouter/no-effort-selection.json"
    ))
    .unwrap();
    for (reasoning, parameters, support, default) in [
        (
            serde_json::json!({"supported_efforts":null}),
            serde_json::json!(["reasoning"]),
            ReasoningEffortSupport::Any,
            None,
        ),
        (
            serde_json::json!({"supported_efforts":["low","high"],"default_effort":"high"}),
            serde_json::json!(["reasoning"]),
            ReasoningEffortSupport::Only([ThinkingLevel::Low, ThinkingLevel::High].into()),
            Some(ThinkingLevel::High),
        ),
        (
            serde_json::Value::Null,
            serde_json::json!([]),
            ReasoningEffortSupport::Only([ThinkingLevel::Off].into()),
            Some(ThinkingLevel::Off),
        ),
    ] {
        let mut row = source["data"][0].clone();
        row["reasoning"] = reasoning;
        row["supported_parameters"] = parameters;
        let id = row["id"].as_str().unwrap();
        let document = serde_json::json!({"data":[row.clone()]}).to_string();
        let body: &'static str = Box::leak(document.into_boxed_str());
        let (http, _) = crate::support::server([(200, body)]);
        let catalogue = Catalogue::new([ProviderRow::openrouter_default()]);
        let resolved = block_on(catalogue.resolve(
            &ModelSlug::parse(&format!("openrouter/{id}")).unwrap(),
            &http,
            &crate::support::credential(),
        ))
        .unwrap();
        assert_eq!(resolved.capabilities.reasoning_efforts, support);
        assert_eq!(
            resolved.capabilities.resolve_reasoning_effort(None).ok(),
            default
        );
        for effort in ThinkingLevel::ALL {
            let expected = match &support {
                ReasoningEffortSupport::Any => true,
                ReasoningEffortSupport::Only(levels) => levels.contains(&effort),
                ReasoningEffortSupport::Unknown => false,
            };
            assert_eq!(
                resolved
                    .capabilities
                    .resolve_reasoning_effort(Some(effort))
                    .is_ok(),
                expected
            );
        }
    }
}
