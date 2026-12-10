//! ACP authentication configuration and provider authentication port.

/// The environment variable holding ACP's network bearer secret.
pub const TOKEN_VAR: &str = "EGO_ACP_TOKEN";

/// A provider the host can authenticate against, advertised as an `agent`
/// authentication method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProvider {
    pub id: String,
    pub name: String,
}

/// Why an authentication request did not complete. No variant carries a
/// secret: secrets never cross ACP, they are entered in the terminal method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRefusal {
    /// The provider has no credential yet. The user logs in with the terminal
    /// method (`ego auth login`).
    Required(String),
    /// The credential store failed.
    Failed(String),
}

/// The host-owned authority behind the `agent` authentication methods; the
/// composition root implements it over the existing `ego auth` code.
pub trait AuthPort: Send + Sync {
    /// The providers a client may authenticate with.
    fn providers(&self) -> Vec<AuthProvider>;

    /// Confirm that `provider` (one of [`AuthPort::providers`]) holds a usable
    /// credential.
    fn login(
        &self,
        provider: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AuthRefusal>> + Send + '_>>;
}
