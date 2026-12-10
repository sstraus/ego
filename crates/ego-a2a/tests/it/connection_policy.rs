//! Contracts for A2A endpoint policy and shared bearer authentication.

use ego_a2a::auth::TOKEN_VAR;
use ego_core::credentials::SecretMaterial;
use ego_core::endpoint::BearerCredential as Secret;
use ego_listen::{BearerCredential, BearerCredentialError};

#[test]
fn empty_a2a_secret_is_refused_and_debug_never_exposes_secret_bytes() {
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
        Some("a2a-secret-never-debugged".to_owned())
    })
    .unwrap();
    let rendered = format!("{credential:?}");
    assert!(!rendered.contains("a2a-secret-never-debugged"));
}

#[test]
fn shared_bearer_matcher_owns_secret_bytes_without_parsing_http() {
    let credential = Secret::new(SecretMaterial::new(b"shared-secret".to_vec()));
    assert!(credential.matches(b"shared-secret"));
    assert!(!credential.matches(b"Bearer shared-secret"));
    assert!(!credential.matches(b""));
    assert!(!format!("{credential:?}").contains("shared-secret"));
}
