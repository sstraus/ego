pub use ego_core::endpoint::{BEARER_SCHEME, BearerCredential, BearerCredentialError};

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_VAR: &str = "EGO_TEST_TOKEN";

    fn credential(token: &str) -> BearerCredential {
        BearerCredential::from_env(TOKEN_VAR, |_| Some(token.to_string()))
            .expect("a non-empty token is admissible")
    }

    #[test]
    fn a_listener_refuses_to_start_without_a_token_and_says_which_variable() {
        let unset = BearerCredential::from_env(TOKEN_VAR, |_| None)
            .expect_err("an absent token was accepted");
        assert_eq!(unset, BearerCredentialError::Unset(TOKEN_VAR));
        assert!(unset.to_string().contains(TOKEN_VAR));

        let empty = BearerCredential::from_env(TOKEN_VAR, |_| Some(String::new()))
            .expect_err("an empty token was accepted");
        assert_eq!(empty, BearerCredentialError::Empty(TOKEN_VAR));
        assert!(empty.to_string().contains(TOKEN_VAR));
    }

    #[test]
    fn the_matching_token_is_admitted_in_either_spelling_of_the_scheme() {
        let credential = credential("s3cret-token");
        for header in [
            "Bearer s3cret-token",
            "bearer s3cret-token",
            "BEARER s3cret-token",
            "Bearer   s3cret-token",
        ] {
            assert!(credential.admits(header.as_bytes()), "{header}");
        }
    }

    #[test]
    fn everything_that_is_not_exactly_the_token_is_refused() {
        let credential = credential("s3cret-token");
        for header in [
            "Bearer s3cret-toke",
            "Bearer s3cret-tokenn",
            "Bearer s3cret-token ",
            "Bearer S3CRET-TOKEN",
            "Bearer ",
            "Bearer",
            "Basic s3cret-token",
            "s3cret-token",
            "",
        ] {
            assert!(
                !credential.admits(header.as_bytes()),
                "admitted {header:?}, which is not the token"
            );
        }
    }

    /// The token must not be recoverable from a diagnostic, which is where a
    /// listener value is most likely to end up.
    #[test]
    fn the_debug_rendering_carries_nothing_of_the_token() {
        let rendered = format!("{:?}", credential("s3cret-token"));
        assert!(!rendered.contains("s3cret-token"), "{rendered}");
    }
}
