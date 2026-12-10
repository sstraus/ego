use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

use ego_ai::http::{HttpCall, PreparedHttpCall};
use ego_core::{
    generator::attempt::DeliveryCertainty,
    permit::{OneHopResponse, PrepareCtx, Tool, TransportError, Typed},
};

const ACCESS: &str =
    "head.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdF8xIn19.sig";

#[derive(Clone, Default)]
struct OAuthFixture(Arc<AtomicUsize>);

impl Http for OAuthFixture {
    fn begin_call(&self) -> Box<dyn HttpCall> {
        Box::new(self.clone())
    }
}

impl HttpCall for OAuthFixture {
    fn execute(
        &mut self,
        call: PreparedHttpCall,
    ) -> BoxFuture<'static, Result<OneHopResponse, TransportError>> {
        let (_, route, _, request) = call.into_parts();
        assert_eq!(route.target().host(), "auth.openai.com");
        assert_eq!(request.path(), "/oauth/token");
        assert!(
            request
                .headers()
                .iter()
                .all(|header| header.name() != "authorization")
        );
        assert!(
            std::str::from_utf8(request.body())
                .unwrap()
                .contains("refresh_token=work-refresh")
        );
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            return Box::pin(async { Ok(OneHopResponse::response(429, Vec::new(), Vec::new())) });
        }
        // Synthetic test credentials supplied by the OAuth transport double.
        Box::pin(async {
            Ok(OneHopResponse::response(
                200,
                Vec::new(),
                serde_json::to_vec(&serde_json::json!({
                    "access_token": ACCESS,
                    "refresh_token": "rotated-refresh",
                    "expires_in": 3600,
                }))
                .unwrap(),
            ))
        })
    }
}

// Catches: the image tool telling the model to fix valid arguments when the
// named login is missing, treating a temporary OAuth refusal as permanent,
// entering the model refresh path for an external login, or refreshing a fresh token.
#[tokio::test]
async fn image_gen_reports_missing_login_and_refreshes_expired_access() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = AuthStore::new(home.path());
    let http = OAuthFixture::default();
    let refresh_http = http.clone();
    let tool = Typed(ImageGen::with_subscription(Arc::new(NamedSubscription {
        store: store.clone(),
        id: "work".into(),
        source: CredentialSource::BuiltIn("openai-codex".into()),
        provider: None,
        http: Some(Arc::new(move |_, _| Arc::new(refresh_http.clone()))),
    })));
    let ctx = PrepareCtx {
        cwd: CanonPath::new(workspace.path().canonicalize().unwrap()),
        resolver: &ego_tools::fs::OsFs,
    };
    let cancel = CancelToken::new();
    let prepare = || {
        tool.prepare_for_run(
            serde_json::json!({"prompt": "a cat", "path": "cat.png"}),
            &ctx,
            &cancel,
            None,
        )
    };
    let error = prepare().await.unwrap_err();
    assert_eq!(error.delivery(), Some(DeliveryCertainty::DefinitelyUnsent));
    let text = error.into_failed_result().model_text();
    for expected in [
        "image_gen",
        "work",
        "no saved login",
        "Retrying unchanged cannot help",
        "ego auth status openai-codex",
        "--account N",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert_eq!(http.0.load(Ordering::SeqCst), 0);

    store
        .put(
            "connection:work",
            crate::auth::AuthEntry::OAuth {
                access: "expired-access".into(),
                refresh: Some("work-refresh".into()),
                expires: Some(0),
                scope_binding: None,
            },
        )
        .unwrap();
    let external = NamedSubscription {
        store: store.clone(),
        id: "work".into(),
        source: CredentialSource::Command("must-not-run-for-images".into()),
        provider: None,
        http: Some(Arc::new({
            let http = http.clone();
            move |_, _| Arc::new(http.clone())
        })),
    };
    let external_error = external.headers_for_run(&cancel, None).await.unwrap_err();
    assert!(
        external_error.contains("uses a separate credential source"),
        "{external_error}"
    );
    assert_eq!(http.0.load(Ordering::SeqCst), 0);

    let error = prepare().await.unwrap_err();
    assert_eq!(error.delivery(), Some(DeliveryCertainty::DefinitelyUnsent));
    let text = error.into_failed_result().model_text();
    for expected in [
        "work",
        "the OAuth refresh service is temporarily unavailable",
        "A later retry may succeed",
        "No image request was sent",
    ] {
        assert!(text.contains(expected), "{text}");
    }

    let call = prepare().await.unwrap();
    let (route, request) = call.web_http_envelope().unwrap();
    assert_eq!(route.target().host(), "chatgpt.com");
    assert_eq!(request.path(), "/backend-api/codex/images/generations");
    assert!(request.headers().iter().any(|header| {
        header.name() == "authorization"
            && header.is_secret()
            && header.value() == format!("Bearer {ACCESS}").as_bytes()
    }));
    prepare().await.unwrap();
    assert_eq!(http.0.load(Ordering::SeqCst), 2);
}
