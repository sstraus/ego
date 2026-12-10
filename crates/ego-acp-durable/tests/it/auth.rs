//! Contracts for ACP bearer authentication before protocol routing.

use ego_acp_durable::auth::TOKEN_VAR;
use ego_listen::{BearerCredential, BearerCredentialError};

#[test]
fn empty_acp_secret_is_refused_and_debug_is_redacted() {
    assert_eq!(
        BearerCredential::from_env(TOKEN_VAR, |_| None).unwrap_err(),
        BearerCredentialError::Unset(TOKEN_VAR)
    );
    assert_eq!(
        BearerCredential::from_env(TOKEN_VAR, |_| Some(String::new())).unwrap_err(),
        BearerCredentialError::Empty(TOKEN_VAR)
    );
    let credential = BearerCredential::from_env(TOKEN_VAR, |name| {
        assert_eq!(name, TOKEN_VAR);
        Some("acp-secret-never-debugged".to_owned())
    })
    .unwrap();
    assert!(!format!("{credential:?}").contains("acp-secret-never-debugged"));
}

#[test]
fn acp_credential_matches_shared_bearer_bytes_only() {
    let credential =
        BearerCredential::from_env(TOKEN_VAR, |_| Some("shared-secret".to_owned())).unwrap();
    assert!(credential.admits(b"Bearer shared-secret"));
    assert!(!credential.admits(b"shared-secret"));
    assert!(!credential.admits(b"Bearer wrong"));
}
