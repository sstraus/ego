//! Authentication methods (`authenticate`, `auth/login`, `auth/logout`).
//!
//! The terminal method is always advertised: it runs `ego auth login`, where
//! a secret is typed on the user's own terminal. The `agent` methods exist
//! only when the host bound an [`AuthPort`]; a request to log in with one
//! confirms the credential through it. No secret passes through ACP, so no
//! form elicitation carries one. `auth/logout` ends no stored credential:
//! removing one is `ego auth logout`, and an ACP connection holds no
//! authenticated state of its own, so it succeeds idempotently.

use super::*;
use crate::auth::{AuthPort, AuthRefusal};
use ego_acp::backend::{AuthChoice, AuthFuture, AuthKind};

/// The id of the terminal authentication method.
const TERMINAL_METHOD: &str = "ego-terminal";

impl<S, E, C, I> DurableBackend<S, E, C, I>
where
    S: SessionStore + 'static,
    E: RunExecutor + 'static,
    C: Clock + 'static,
    I: IdSource + 'static,
{
    fn auth_port(&self) -> Option<Arc<dyn AuthPort>> {
        self.notices
            .auth
            .lock()
            .expect("auth port lock poisoned")
            .clone()
    }

    pub(super) fn auth_methods_durable(&self) -> Vec<AuthChoice> {
        let mut methods = vec![AuthChoice {
            id: TERMINAL_METHOD.to_owned(),
            name: "Log in with the ego terminal".to_owned(),
            kind: AuthKind::Terminal {
                args: vec!["auth".to_owned(), "login".to_owned()],
            },
        }];
        if let Some(port) = self.auth_port() {
            methods.extend(port.providers().into_iter().map(|provider| AuthChoice {
                id: provider.id,
                name: provider.name,
                kind: AuthKind::Agent,
            }));
        }
        methods
    }

    pub(super) fn authenticate_durable(&self, method_id: String) -> AuthFuture {
        let port = self.auth_port();
        Box::pin(async move {
            let Some(port) = port else {
                return Err(Error::invalid_params()
                    .data(format!("unknown authentication method {method_id}")));
            };
            match port.login(&method_id).await {
                Ok(()) => Ok(()),
                Err(AuthRefusal::Required(message)) => Err(Error::auth_required().data(message)),
                Err(AuthRefusal::Failed(message)) => Err(Error::internal_error().data(message)),
            }
        })
    }
}
