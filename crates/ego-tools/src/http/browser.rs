//! Browser navigation headers for credential-free HTTPS `web_fetch`.
//!
//! Only the request headers change. The guarded client keeps its TLS stack,
//! the platform certificate verifier, pinned DNS and redirect policy.

use ego_core::permit::{HttpRequest, TransportError, TransportFailure};

use super::definitely_unsent;

const SEC_CH_UA: &str = r#""Chromium";v="148", "Google Chrome";v="148", "Not/A)Brand";v="99""#;

#[cfg(target_os = "macos")]
const PLATFORM: (&str, &str) = (
    "\"macOS\"",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36",
);
#[cfg(target_os = "windows")]
const PLATFORM: (&str, &str) = (
    "\"Windows\"",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36",
);
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const PLATFORM: (&str, &str) = (
    "\"Linux\"",
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36",
);

/// The fixed navigation header set. `Accept-Encoding` is absent because the
/// guarded client does not decode compressed bodies.
pub(super) fn navigation_headers() -> [(&'static str, &'static str); 10] {
    let (platform, user_agent) = PLATFORM;
    [
        ("sec-ch-ua", SEC_CH_UA),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", platform),
        ("user-agent", user_agent),
        ("sec-fetch-dest", "document"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-site", "none"),
        (
            "accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
        ),
        ("accept-language", "en-US,en;q=0.9"),
        ("priority", "u=0, i"),
    ]
}

/// The profile applies only to a plain GET. A caller header or body could
/// carry a credential or change the request the profile describes.
pub(super) fn admit(request: &HttpRequest) -> Result<(), TransportError> {
    if request.method() != "GET" || !request.headers().is_empty() || !request.body().is_empty() {
        return Err(definitely_unsent(TransportFailure::AuthorityMismatch));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
