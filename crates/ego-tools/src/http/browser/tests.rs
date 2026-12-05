use ego_core::permit::{HttpHeader, HttpRequest, TransportFailure};

use super::super::outgoing_request;

fn sent_headers(request: &HttpRequest, browser_profile: bool) -> reqwest::header::HeaderMap {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    outgoing_request(
        &client,
        request,
        "https://docs.test/".to_owned(),
        browser_profile,
    )
    .unwrap()
    .build()
    .unwrap()
    .headers()
    .clone()
}

// Catches: the profile sends no browser navigation headers, advertises
// compressed encodings the guarded client cannot decode, or leaks onto
// requests outside the profile.
#[test]
fn browser_profile_adds_navigation_headers_only_to_its_requests() {
    let request = HttpRequest::get("/").unwrap();
    let headers = sent_headers(&request, true);
    let user_agent = headers["user-agent"].to_str().unwrap();
    assert!(user_agent.starts_with("Mozilla/5.0 ") && user_agent.contains("Chrome/148.0.0.0"));
    assert_eq!(headers["sec-fetch-mode"], "navigate");
    assert_eq!(headers["sec-fetch-dest"], "document");
    assert_eq!(headers["sec-ch-ua-mobile"], "?0");
    let platform = match std::env::consts::OS {
        "macos" => "\"macOS\"",
        "windows" => "\"Windows\"",
        _ => "\"Linux\"",
    };
    assert_eq!(headers["sec-ch-ua-platform"], platform);
    assert!(headers["accept"].to_str().unwrap().starts_with("text/html"));
    assert!(headers.contains_key("accept-language"));
    for absent in ["accept-encoding", "cookie", "authorization"] {
        assert!(!headers.contains_key(absent), "{absent}");
    }
    assert!(sent_headers(&request, false).is_empty());
}

// Catches: a caller header, such as a credential, is merged into the
// browser profile instead of refusing the request before it is sent.
#[test]
fn browser_profile_refuses_caller_headers_before_sending() {
    let header = HttpHeader::new("authorization", b"Bearer secret".to_vec()).unwrap();
    let request = HttpRequest::new("GET", "/", vec![header], Vec::new()).unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let error = outgoing_request(&client, &request, "https://docs.test/".to_owned(), true)
        .expect_err("refused");
    assert!(matches!(
        error.failure(),
        TransportFailure::AuthorityMismatch
    ));
}
