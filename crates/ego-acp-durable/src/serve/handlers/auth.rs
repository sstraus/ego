//! ACP v1 authentication methods.
//!
//! The terminal method runs `ego auth login`. Agent methods use the bound
//! [`crate::auth::AuthPort`] to confirm a credential. Provider credentials belong to the
//! terminal login flow. There is no ACP connection-owned authentication state.

use super::*;
use crate::auth::AuthRefusal;

/// The id of the terminal authentication method.
const TERMINAL_METHOD: &str = "ego-terminal";

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    /// Advertise terminal authentication only to clients that enable it.
    pub(super) fn auth_methods_v1(&self, terminal: bool) -> Vec<v1::AuthMethod> {
        let mut methods = Vec::new();
        if terminal {
            methods.push(v1::AuthMethod::Terminal(
                v1::AuthMethodTerminal::new(TERMINAL_METHOD, "Log in with the ego terminal")
                    .args(vec!["auth".to_owned(), "login".to_owned()]),
            ));
        }
        if let Some(port) = &self.auth {
            methods.extend(port.providers().into_iter().map(|provider| {
                v1::AuthMethod::Agent(v1::AuthMethodAgent::new(provider.id, provider.name))
            }));
        }
        methods
    }

    pub(super) async fn authenticate(&self, method_id: String) -> Result<(), Error> {
        let port = self
            .auth
            .as_ref()
            .filter(|port| {
                port.providers()
                    .iter()
                    .any(|provider| provider.id == method_id)
            })
            .ok_or_else(|| {
                Error::invalid_params().data(format!("unknown authentication method {method_id}"))
            })?;
        match port.login(&method_id).await {
            Ok(()) => Ok(()),
            Err(AuthRefusal::Required(message)) => Err(Error::auth_required().data(message)),
            Err(AuthRefusal::Failed(message)) => Err(Error::internal_error().data(message)),
        }
    }
}
