//! `image_gen`: one generated image, written to the workspace.
//!
//! The subscription and paid API backends use standalone Images requests.
//! Both bind the prompt to a guarded network operation and authorize the
//! generated file's exact destination before sending the prompt. The
//! subscription uses the selected login and its allowance. The public Images
//! API uses `OPENAI_API_KEY` and requires explicit paid consent.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use ego_core::generator::attempt::DeliveryCertainty;
use ego_core::permit::{
    Change, GuardedIo, HttpHeader, HttpRequest, HttpRoute, HttpScheme, NetworkTarget,
    OneHopResponse, Op, PrepareCtx, PreparedCall, ToolError, ToolResult, TypedTool,
};
use ego_core::turn::CancelToken;
use futures::{FutureExt as _, StreamExt as _, future::BoxFuture};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::batch_write::write_evidence;
use super::{resolve_target, wrong_op};

const API_HOST: &str = "api.openai.com";
const API_MODEL: &str = "gpt-image-2";
const API_PRODUCER: &str = "api.openai.com gpt-image-2";
const SUBSCRIPTION_PRODUCER: &str = "chatgpt.com subscription gpt-image-2";
const SUBSCRIPTION_HOST: &str = "chatgpt.com";
const MEDIA_TYPE: &str = "image/png";
const KEY_VAR: &str = "OPENAI_API_KEY";
const MAX_PROMPT_BYTES: usize = 32 * 1024;
/// A 3840x2160 PNG is a few megabytes of binary and a third more as base64.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(300);
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// Provides the selected login's headers at call preparation, before the
/// request is bound to the permit. Credentials must be marked secret.
pub trait SubscriptionAccess: Send + Sync {
    fn headers(&self) -> Result<Vec<HttpHeader>, String>;

    fn headers_for_run<'a>(
        &'a self,
        _cancel: &'a CancelToken,
        _deadline: Option<Instant>,
    ) -> BoxFuture<'a, Result<Vec<HttpHeader>, String>> {
        Box::pin(futures::future::ready(self.headers()))
    }

    /// Recovery guidance for a subscription request rejected by the backend.
    fn unauthorized(&self) -> String;
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageGenParams {
    /// What to draw. For a layout, quote any text verbatim and name the intended use.
    pub prompt: String,
    /// Where to write the PNG, absolute or relative to the working directory.
    /// The parent directory must exist and the file must not. Default: a new
    /// `generated-<id>.png` in the working directory.
    #[serde(default)]
    pub path: Option<String>,
    /// `auto` (default), `1024x1024`, `1536x1024`, `1024x1536`, or `WIDTHxHEIGHT`:
    /// both edges a multiple of 16, longest edge at most 3840, ratio at most 3:1,
    /// 655360 to 8294400 pixels in total. The result reports the actual dimensions.
    #[serde(default)]
    pub size: Option<String>,
    /// `low` (fast draft), `medium`, `high`, or `auto` (default).
    #[serde(default)]
    pub quality: Option<String>,
    /// Consent to a per-image charge. Required (true) only when the tool uses an
    /// OpenAI API key; ignored when it uses the ChatGPT subscription.
    #[serde(default)]
    pub allow_paid: bool,
}

enum Backend {
    ApiKey(ego_core::credentials::SecretMaterial),
    Subscription(Arc<dyn SubscriptionAccess>),
}

pub struct ImageGen {
    backend: Backend,
}

impl ImageGen {
    /// The Images API with an explicit key.
    pub fn new(key: ego_core::credentials::SecretMaterial) -> Self {
        Self {
            backend: Backend::ApiKey(key),
        }
    }

    /// The ChatGPT subscription, through the provider layer's login.
    pub fn with_subscription(access: Arc<dyn SubscriptionAccess>) -> Self {
        Self {
            backend: Backend::Subscription(access),
        }
    }

    /// `None` when `OPENAI_API_KEY` is unset or blank.
    pub fn from_environment() -> Option<Self> {
        let key = std::env::var(KEY_VAR).ok()?;
        if key.trim().is_empty() {
            return None;
        }
        Some(Self::new(ego_core::credentials::SecretMaterial::new(
            key.into_bytes(),
        )))
    }

    fn producer(&self) -> &'static str {
        match self.backend {
            Backend::ApiKey(_) => API_PRODUCER,
            Backend::Subscription(_) => SUBSCRIPTION_PRODUCER,
        }
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParams(message.into())
}

fn failure(message: impl Into<String>) -> ToolError {
    ToolError::foreign(message, DeliveryCertainty::PossiblySent)
}

/// The `gpt-image-2` size rule: `auto`, or `WIDTHxHEIGHT` with both edges a
/// multiple of 16, the longest at most 3840, the ratio at most 3:1 and the
/// pixel count within 655,360 to 8,294,400.
fn valid_size(size: &str) -> bool {
    if size == "auto" {
        return true;
    }
    let Some((width, height)) = size.split_once('x') else {
        return false;
    };
    let (Ok(width), Ok(height)) = (width.parse::<u64>(), height.parse::<u64>()) else {
        return false;
    };
    let (long, short) = (width.max(height), width.min(height));
    short > 0
        && width.is_multiple_of(16)
        && height.is_multiple_of(16)
        && long <= 3840
        && long <= short * 3
        && (655_360..=8_294_400).contains(&(width * height))
}

impl Backend {
    fn request(
        &self,
        prompt: &str,
        size: &str,
        quality: &str,
        subscription_headers: impl FnOnce(&dyn SubscriptionAccess) -> Result<Vec<HttpHeader>, String>,
    ) -> Result<(HttpRoute, HttpRequest), ToolError> {
        let (host, path, auth, body) = match self {
            Self::ApiKey(key) => (
                API_HOST,
                "/v1/images/generations",
                vec![
                    HttpHeader::secret(
                        "authorization",
                        ego_core::credentials::SecretMaterial::new(
                            [b"Bearer ".as_slice(), key.expose_secret_bytes()].concat(),
                        ),
                    )
                    .map_err(|_| invalid("OPENAI_API_KEY is not a valid HTTP header"))?,
                ],
                json!({
                    "model": API_MODEL,
                    "prompt": prompt,
                    "n": 1,
                    "size": size,
                    "quality": quality,
                    "output_format": "png",
                }),
            ),
            Self::Subscription(access) => (
                SUBSCRIPTION_HOST,
                "/backend-api/codex/images/generations",
                subscription_headers(access.as_ref()).map_err(|error| {
                    ToolError::foreign(error, DeliveryCertainty::DefinitelyUnsent)
                })?,
                json!({
                    "model": API_MODEL,
                    "prompt": prompt,
                    "size": size,
                    "quality": quality,
                    "background": "opaque",
                }),
            ),
        };
        let target = NetworkTarget::new(host, 443).map_err(|_| invalid("invalid image target"))?;
        let route = HttpRoute::new(HttpScheme::Https, target)
            .map_err(|_| invalid("invalid image route"))?;
        let mut headers = vec![
            HttpHeader::new("content-type", b"application/json".to_vec())
                .map_err(|_| invalid("invalid content type"))?,
        ];
        headers.extend(auth);
        let body = serde_json::to_vec(&body).map_err(|_| invalid("invalid image request"))?;
        let request = HttpRequest::new("POST", path, headers, body)
            .map_err(|_| invalid("invalid image request"))?;
        Ok((route, request))
    }
}

impl ImageGen {
    fn validate(
        &self,
        params: &ImageGenParams,
        ctx: &PrepareCtx<'_>,
    ) -> Result<ego_core::permit::CanonPath, ToolError> {
        if matches!(self.backend, Backend::ApiKey(_)) && !params.allow_paid {
            return Err(invalid(
                "image generation requires explicit cost consent: allow_paid=true",
            ));
        }
        if params.prompt.trim().is_empty() || params.prompt.len() > MAX_PROMPT_BYTES {
            return Err(invalid(format!(
                "prompt must contain 1 to {MAX_PROMPT_BYTES} bytes"
            )));
        }
        let size = params.size.as_deref().unwrap_or("auto");
        if !valid_size(size) {
            return Err(invalid(
                "size must be auto or WIDTHxHEIGHT: both edges a multiple of 16, longest edge at most 3840, ratio at most 3:1, 655360 to 8294400 pixels",
            ));
        }
        let quality = params.quality.as_deref().unwrap_or("auto");
        if !matches!(quality, "low" | "medium" | "high" | "auto") {
            return Err(invalid("quality must be low, medium, high or auto"));
        }
        Ok(match &params.path {
            Some(path) => {
                let target = resolve_target(ctx, path)?;
                if ctx.resolver.canonicalize(target.as_path()).is_ok() {
                    return Err(invalid(format!(
                        "{path} already exists; image_gen never overwrites. Choose a new path"
                    )));
                }
                target
            }
            None => {
                let id = hex12(&Sha256::digest(params.prompt.as_bytes()));
                let mut chosen = None;
                for attempt in 0..100u32 {
                    let name = match attempt {
                        0 => format!("generated-{id}.png"),
                        n => format!("generated-{id}-{n}.png"),
                    };
                    let target = resolve_target(ctx, &name)?;
                    if ctx.resolver.canonicalize(target.as_path()).is_err() {
                        chosen = Some(target);
                        break;
                    }
                }
                chosen.ok_or_else(|| invalid("100 default image names are taken; pass path"))?
            }
        })
    }

    fn seal(
        &self,
        params: &ImageGenParams,
        path: ego_core::permit::CanonPath,
        subscription_headers: impl FnOnce(&dyn SubscriptionAccess) -> Result<Vec<HttpHeader>, String>,
    ) -> Result<PreparedCall, ToolError> {
        let (route, request) = self.backend.request(
            &params.prompt,
            params.size.as_deref().unwrap_or("auto"),
            params.quality.as_deref().unwrap_or("auto"),
            subscription_headers,
        )?;
        Ok(
            PreparedCall::web_http(self.name(), route, request).with_op(Op::Write {
                path,
                change: Change::Generated {
                    media_type: MEDIA_TYPE.into(),
                    producer: self.producer().into(),
                },
            }),
        )
    }
}

impl TypedTool for ImageGen {
    type Params = ImageGenParams;
    fn name(&self) -> &str {
        ego_core::tool_catalogue::IMAGE_GEN.name
    }
    fn description(&self) -> &str {
        match self.backend {
            Backend::ApiKey(_) => {
                "Generate one raster image from a text prompt with OpenAI gpt-image-2 and write it as a PNG file in the workspace. Sends the prompt to api.openai.com using OPENAI_API_KEY; each image is charged to that account, so allow_paid=true is required. Needs network and file-write permission. Never overwrites a file. Returns the written path; make one call per image. Use it for photos, illustrations, textures, sprites and mockups, not for icons or diagrams that code can draw. Editing an existing image is not supported."
            }
            Backend::Subscription(_) => {
                "Generate one raster image from a text prompt with the signed-in ChatGPT subscription and write it as a PNG file in the workspace. Sends the prompt to chatgpt.com; it uses the subscription's allowance and needs no API key. Needs network and file-write permission. Never overwrites a file. Returns the written path; make one call per image. Use it for photos, illustrations, textures, sprites and mockups, not for icons or diagrams that code can draw. Editing an existing image is not supported."
            }
        }
    }
    fn prepare_typed(
        &self,
        params: Self::Params,
        ctx: &PrepareCtx<'_>,
    ) -> Result<PreparedCall, ToolError> {
        let path = self.validate(&params, ctx)?;
        self.seal(&params, path, |access| access.headers())
    }

    fn prepare_typed_for_run<'a>(
        &'a self,
        params: Self::Params,
        ctx: &'a PrepareCtx<'_>,
        cancel: &'a CancelToken,
        deadline: Option<Instant>,
    ) -> BoxFuture<'a, Result<PreparedCall, ToolError>> {
        Box::pin(async move {
            let path = self.validate(&params, ctx)?;
            match &self.backend {
                Backend::ApiKey(_) => self.seal(&params, path, |access| access.headers()),
                Backend::Subscription(access) => {
                    let headers = access.headers_for_run(cancel, deadline).await;
                    self.seal(&params, path, |_| headers)
                }
            }
        })
    }

    fn execute<'a, 'io>(
        &'a self,
        call: PreparedCall,
        io: &'a dyn GuardedIo<'io>,
    ) -> BoxFuture<'a, Result<ToolResult, ToolError>>
    where
        'io: 'a,
    {
        Box::pin(async move {
            let request = call
                .web_http_envelope()
                .ok_or_else(|| invalid("missing image request"))?
                .1
                .clone();
            let path = match call.ops() {
                [
                    Op::Connect { .. },
                    Op::Write {
                        path,
                        change: Change::Generated { .. },
                    },
                ] => path.clone(),
                _ => return Err(wrong_op(self.name())),
            };
            let subscription = match &self.backend {
                Backend::Subscription(access) => Some(access),
                Backend::ApiKey(_) => None,
            };
            let fetched = async {
                let response = io
                    .guarded_http(call, request)
                    .await
                    .map_err(|error| ToolError::foreign(error.to_string(), error.delivery()))?;
                let OneHopResponse::Response {
                    status, mut body, ..
                } = response
                else {
                    return Err(failure(
                        "image backend redirect refused; credentials were not forwarded",
                    ));
                };
                if status == 401
                    && let Some(access) = subscription
                {
                    return Err(failure(access.unauthorized()));
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = body.next().await {
                    let chunk = chunk
                        .map_err(|error| ToolError::foreign(error.to_string(), error.delivery()))?;
                    if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(bytes.len()) {
                        return Err(failure("image response exceeds 64 MiB"));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                if !(200..300).contains(&status) {
                    return Err(failure(format!(
                        "image backend returned HTTP {status}: {}",
                        api_error(&bytes)
                    )));
                }
                decode_images_api(&bytes)
            };
            let mut timer = crate::exec::runtime_handle().spawn(async {
                tokio::time::sleep(TIMEOUT).await;
            });
            let outcome = match futures::future::select(fetched.boxed(), &mut timer).await {
                futures::future::Either::Left((outcome, _)) => outcome,
                futures::future::Either::Right(_) => {
                    Err(failure("image generation exceeded 300 seconds"))
                }
            };
            timer.abort();
            let (png, usage) = outcome?;
            let dimensions = png_dimensions(&png);
            let attempt = io.create_attempt(&path, &png);
            let (result, evidence) = write_evidence(
                io,
                &path,
                attempt,
                None,
                format!(" ({} bytes, PNG)", png.len()),
            );
            match result {
                Ok(()) => Ok(ToolResult::builtin(
                    json!({
                        "status": "completed",
                        "path": path.to_string(),
                        "bytes": png.len(),
                        "width": dimensions.map(|(width, _)| width),
                        "height": dimensions.map(|(_, height)| height),
                        "media_type": MEDIA_TYPE,
                        "via": if subscription.is_some() { "chatgpt-subscription" } else { API_MODEL },
                        "usage": usage,
                    })
                    .to_string(),
                )
                .with_file_writes(vec![evidence])),
                Err(error) => Err(ToolError::WriteFailed(Box::new(
                    ToolResult::builtin(
                        json!({
                            "status": "failed",
                            "path": path.to_string(),
                            "error": error.to_string(),
                            "possibly_modified": evidence.possibly_modified,
                        })
                        .to_string(),
                    )
                    .with_file_writes(vec![evidence]),
                ))),
            }
        })
    }
}

/// Width and height from the PNG's IHDR chunk, when it is there.
fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    (png.get(12..16) == Some(b"IHDR".as_slice())).then(|| {
        let word = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().expect("4 bytes"));
        (png.len() >= 24).then(|| (word(16), word(20)))
    })?
}

/// Check the PNG container without inflating provider-controlled image data.
fn complete_png(png: &[u8]) -> bool {
    let Some(mut chunks) = png.strip_prefix(PNG_MAGIC) else {
        return false;
    };
    if !chunks.starts_with(b"\0\0\0\x0dIHDR")
        || !png_dimensions(png).is_some_and(|(width, height)| width > 0 && height > 0)
    {
        return false;
    }
    let mut image_data = false;
    while let Some(header) = chunks.get(..8) {
        let len = u32::from_be_bytes(header[..4].try_into().expect("4 bytes")) as usize;
        let Some(tail) = chunks
            .get(8..)
            .and_then(|bytes| bytes.get(len..))
            .and_then(|bytes| bytes.get(4..))
        else {
            return false;
        };
        match &header[4..] {
            b"IDAT" => image_data |= len > 0,
            b"IEND" => return len == 0 && image_data && tail.is_empty(),
            _ => {}
        }
        chunks = tail;
    }
    false
}

fn png_from_base64(encoded: &str) -> Result<Vec<u8>, ToolError> {
    let png = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .map_err(|_| failure("image backend returned invalid base64"))?;
    if !png.starts_with(PNG_MAGIC) {
        return Err(failure("image backend did not return a PNG"));
    }
    if !complete_png(&png) {
        return Err(failure("image backend returned an incomplete PNG"));
    }
    Ok(png)
}

/// The PNG and the usage object, from the Images API response body.
fn decode_images_api(bytes: &[u8]) -> Result<(Vec<u8>, Value), ToolError> {
    #[derive(Deserialize)]
    struct Response {
        data: Vec<Image>,
        #[serde(default)]
        usage: Value,
    }
    #[derive(Deserialize)]
    struct Image {
        b64_json: Option<String>,
    }
    let response: Response =
        serde_json::from_slice(bytes).map_err(|_| failure("invalid image API response"))?;
    let encoded = response
        .data
        .into_iter()
        .find_map(|image| image.b64_json)
        .ok_or_else(|| failure("image API response carried no image"))?;
    Ok((png_from_base64(&encoded)?, response.usage))
}

/// The provider's own error message, bounded; never the request or a key.
fn api_error(bytes: &[u8]) -> String {
    let parsed = serde_json::from_slice::<Value>(bytes).ok();
    let message = parsed
        .as_ref()
        .and_then(|value| {
            value["error"]["message"]
                .as_str()
                .or_else(|| value["detail"].as_str())
        })
        .map(str::to_owned)
        .unwrap_or_else(|| "no error message".to_owned());
    message.chars().take(512).collect()
}

fn hex12(digest: &[u8]) -> String {
    digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_only_and_truncated_pngs_are_rejected() {
        let png = include_bytes!("../../tests/fixtures/read-images/red.png");
        let b64 = base64::engine::general_purpose::STANDARD;
        for cut in [8, 24, png.len() - 1] {
            assert!(
                png_from_base64(&b64.encode(&png[..cut])).is_err(),
                "cut={cut}"
            );
        }
        assert_eq!(png_from_base64(&b64.encode(png)).unwrap(), png.as_slice());
    }
}
