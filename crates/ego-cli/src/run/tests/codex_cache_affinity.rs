//! Shipped catalogue facts -> turn cache resolution -> Codex wire routing.
//!
//! Test-nucleus contract N2: a default Codex generation
//! carries the prompt-cache key and the session routing headers; an explicit
//! `cache = "none"` carries none of them.
use ego_ai::provider::ProviderRow;
use ego_ai::wire::openai_codex_responses::OpenAiCodexResponses;
use ego_core::config::Mode;
use ego_core::generator::capabilities::CacheRetention;
use serde_json::Value;

use super::default_native_search::{dispatch_with_cache, profile};
use crate::ai_test_support::{Answer, StubServer};

const ROUTING_HEADERS: [&str; 2] = ["session-id", "x-client-request-id"];

/// The cache key and the routing headers of the one request a turn sends.
async fn routing(cache: Option<CacheRetention>) -> (Option<String>, Vec<(String, String)>) {
    // Only the outgoing request is under test; the empty failing answer makes
    // no provider-response assumption.
    let http = StubServer::new([Answer {
        status: 503,
        body: String::new(),
        headers: Vec::new(),
    }]);
    let profile = profile(
        ProviderRow::openai_codex_default(),
        &OpenAiCodexResponses,
        "openai-codex/gpt-6.3-astra",
        http.clone(),
        None,
    );
    dispatch_with_cache(vec![profile], None, Mode::Default, cache).await;
    let asked = http.asked();
    assert_eq!(asked.len(), 1, "cache={cache:?}");
    let body: Value = serde_json::from_str(asked[0].body.as_deref().unwrap()).unwrap();
    let key = body
        .get("prompt_cache_key")
        .map(|key| key.as_str().expect("a string key").to_owned());
    let headers = asked[0]
        .headers
        .iter()
        .filter(|(name, _)| ROUTING_HEADERS.contains(&name.to_ascii_lowercase().as_str()))
        .cloned()
        .collect();
    (key, headers)
}

// Catches: #1482-3fa2, the shipped Codex rows resolving the implicit default to
// no cache, so every request lost its key and session routing headers; and an
// explicit disable that still routes by the prefix key.
#[tokio::test]
async fn codex_default_routes_by_prefix_key_and_explicit_none_sends_no_affinity() {
    let (key, headers) = routing(None).await;
    let key = key.expect("the implicit default sends prompt_cache_key");
    assert_eq!(key.len(), 64);
    assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(
        headers,
        vec![
            ("session-id".to_owned(), key.clone()),
            ("x-client-request-id".to_owned(), key.clone()),
        ]
    );

    // Another session with the same model, system text and tools shares the key.
    assert_eq!(
        routing(Some(CacheRetention::Short)).await,
        (Some(key.clone()), headers)
    );

    assert_eq!(routing(Some(CacheRetention::None)).await, (None, vec![]));
}
