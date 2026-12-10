//! Binds an image tool to the run's named subscription account.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use ego_ai::http::Http;
use ego_ai::provider::ProviderRow;
use ego_core::{
    config::{AuthProviderLayer, Effective, Network},
    event::domain::CancelCause,
    permit::{CanonPath, Confinement, HttpHeader, RunConfinement},
    turn::CancelToken,
};
use ego_tools::{
    exec::HttpCallTimeout,
    http::InferenceHttpPorts,
    tools::{ImageGen, SubscriptionAccess},
};

use futures::future::BoxFuture;

use crate::auth::{AuthStore, CredentialSource, ImageLoginError, connection_refresh_source};
use crate::cli::Args;
use crate::provider_http::ProviderHttpAdapter;

pub(crate) fn for_run(
    effective: &Effective,
    args: &Args,
    home: Option<&Path>,
    root: &Path,
) -> Option<ImageGen> {
    let model = args
        .model
        .as_deref()
        .or_else(|| effective.model.as_ref().map(|model| model.0.as_str()))?;
    let (provider, _) = model.split_once('/')?;
    if provider != "openai-codex" {
        return None;
    }
    let (id, _) = crate::models::instance_discovery_connection(
        &effective.providers,
        &effective.connections,
        &effective.account_numbers,
        effective.connection.as_deref(),
        Some(provider),
    )
    .ok()??;
    let home = home?;
    let auth = effective.auth.get(provider);
    let source = connection_refresh_source(
        provider,
        auth.and_then(|config| config.credential_command.as_deref()),
        Some(home),
    );
    let offline = args.offline || effective.network == Network::Off;
    let http: Option<Arc<RefreshHttp>> = if offline {
        None
    } else {
        let confinement =
            RunConfinement::new(Confinement::Off, false, CanonPath::new(root)).ok()?;
        let timeout = HttpCallTimeout::new(Duration::from_secs(15)).expect("valid OAuth timeout");
        let proxy = args.proxy.clone();
        Some(Arc::new(move |cancel, deadline| {
            let ports =
                InferenceHttpPorts::new_scoped(confinement.clone(), cancel, timeout, deadline);
            Arc::new(ProviderHttpAdapter::inference(Arc::new(ports)).with_proxy(proxy.clone()))
        }))
    };
    Some(ImageGen::with_subscription(Arc::new(NamedSubscription {
        store: AuthStore::new(home),
        id,
        source,
        provider: auth.cloned(),
        http,
    })))
}

type RefreshHttp = dyn Fn(CancelToken, Option<Instant>) -> Arc<dyn Http> + Send + Sync;

#[derive(Clone)]
struct NamedSubscription {
    store: AuthStore,
    id: String,
    source: CredentialSource,
    provider: Option<AuthProviderLayer>,
    http: Option<Arc<RefreshHttp>>,
}

impl NamedSubscription {
    fn login_error(&self, cause: &str) -> String {
        let hint = crate::auth::renewal_hint("openai-codex");
        format!(
            "image_gen cannot use subscription connection {}: {cause}. Retrying unchanged cannot help while this condition persists. Ask the user to check the login for this connection: {hint}.",
            self.id
        )
    }

    fn preparation_error(&self, cause: &str, action: &str) -> String {
        format!(
            "image_gen cannot use subscription connection {}: {cause}. No image request was sent. {action}",
            self.id
        )
    }

    fn image_headers(
        &self,
        headers: Result<Vec<HttpHeader>, ImageLoginError>,
    ) -> Result<Vec<HttpHeader>, String> {
        let mut headers = headers.map_err(|error| match error {
            ImageLoginError::Login(cause) => self.login_error(cause),
            ImageLoginError::RetryLater(cause) => {
                self.preparation_error(cause, "A later retry may succeed.")
            }
        })?;
        // This endpoint consumes the subscription bearer and account ID.
        // Responses-specific protocol headers do not apply here.
        headers.retain(HttpHeader::is_secret);
        for (name, value) in ProviderRow::openai_codex_default().extra_headers {
            headers.push(
                HttpHeader::new(&name, value.into_bytes())
                    .map_err(|_| self.login_error("invalid client identity header"))?,
            );
        }
        Ok(headers)
    }
}

impl SubscriptionAccess for NamedSubscription {
    fn headers(&self) -> Result<Vec<HttpHeader>, String> {
        self.image_headers(self.store.subscription_image_headers(&self.id))
    }

    fn headers_for_run<'a>(
        &'a self,
        cancel: &'a CancelToken,
        deadline: Option<Instant>,
    ) -> BoxFuture<'a, Result<Vec<HttpHeader>, String>> {
        Box::pin(async move {
            let http = self
                .http
                .as_ref()
                .map(|http| http(cancel.clone(), deadline));
            let refresh = self.store.refresh_subscription_image_headers(
                &self.id,
                self.source.clone(),
                self.provider.as_ref(),
                http.as_deref(),
                cancel,
                deadline,
            );
            let deadline_elapsed = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let result = tokio::select! {
                biased;
                _ = deadline_elapsed => {
                    cancel.cancel(CancelCause::Timeout);
                    None
                }
                _ = cancel.cancelled() => None,
                result = refresh => Some(result),
            };
            match (cancel.cause(), result) {
                (Some(CancelCause::Timeout), _) => Err(self.preparation_error(
                    "the run timed out during login preparation",
                    "Start a new run to try again.",
                )),
                (Some(_), _) => Err(self.preparation_error(
                    "the run was cancelled during login preparation",
                    "Start a new run to try again.",
                )),
                (None, Some(headers)) => self.image_headers(headers),
                (None, _) => Err(self.preparation_error(
                    "could not prepare the saved OAuth login",
                    "A later retry may succeed.",
                )),
            }
        })
    }

    fn unauthorized(&self) -> String {
        self.login_error("the image backend rejected its bearer (HTTP 401)")
    }
}

#[cfg(test)]
mod tests;
