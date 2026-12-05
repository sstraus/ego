//! Durable failures mapped to ACP errors.

use super::*;

pub(crate) fn control_error(error: &ControlError) -> Error {
    match error {
        // Both name a value the caller sent, so both are the caller's
        // parameters being wrong rather than ego failing.
        ControlError::Unavailable { .. }
        | ControlError::Refused { .. }
        | ControlError::MissingCapabilities { .. } => {
            Error::new(i32::from(ErrorCode::INVALID_PARAMS), error.to_string())
        }
        ControlError::Internal(message) => Error::internal_error().data(message.clone()),
    }
}

pub(crate) fn parse_session(id: &v1::SessionId) -> Result<SessionId, Error> {
    id.to_string()
        .parse::<SessionId>()
        .map_err(|_| Error::invalid_params().data(format!("invalid ACP session id {id}")))
}

/// What a lifecycle refusal is, in the only vocabulary a host acts on.
///
/// Exhaustive on purpose. The blanket `impl Display` this replaced answered
/// `invalid_params` to every one of these, which told a host its request was
/// malformed when the session was missing, when another writer held it for the
/// length of an append, and when ego itself had failed — three different things
/// to do, given one answer that is right for none of them. Matching the enum
/// means a variant added later cannot inherit a verdict nobody chose for it.
pub(crate) fn lifecycle_error(error: &LifecycleError) -> Error {
    let code = match error {
        // The id was well-formed and names nothing, or names something that is
        // gone. A caller cannot fix either by sending better parameters.
        LifecycleError::UnknownSession {
            session,
            store_root,
        } => {
            return Error::new(ErrorCode::RESOURCE_NOT_FOUND, error.to_string())
                .data(serde_json::json!({ "sessionId": session, "storeRoot": store_root }));
        }
        LifecycleError::Deleted => ErrorCode::RESOURCE_NOT_FOUND,
        // Transient by construction: another writer has the session, or moved
        // it under this request. Retrying is what these are for, and both
        // methods are idempotent so retrying is safe.
        LifecycleError::LeaseHeld | LifecycleError::Active | LifecycleError::Conflict => {
            return custom(SESSION_BUSY, KIND_SESSION_BUSY, error.to_string(), None);
        }
        LifecycleError::Held => {
            return custom(SESSION_HELD, KIND_SESSION_HELD, error.to_string(), None);
        }
        LifecycleError::EffectUncertain => {
            return custom(
                EFFECT_UNCERTAIN,
                KIND_EFFECT_UNCERTAIN,
                "the last run may have changed something before it stopped; close this session with 'session/close'",
                None,
            );
        }
        // ego failed. Not the caller's parameters, and not something a retry
        // is promised to fix.
        LifecycleError::Store(_)
        | LifecycleError::Replay(_)
        | LifecycleError::Ancestry(_)
        | LifecycleError::Evidence(_)
        | LifecycleError::Run(_)
        | LifecycleError::NotPublished(_) => ErrorCode::INTERNAL_ERROR,
        // What the caller asked for, refused on its own terms.
        LifecycleError::InvalidCursor
        | LifecycleError::InvalidLimit
        | LifecycleError::InvalidText
        | LifecycleError::RootMismatch { .. }
        | LifecycleError::NotPaused { .. }
        | LifecycleError::Goal(_)
        | LifecycleError::Fork(_) => ErrorCode::INVALID_PARAMS,
    };
    Error::from(code).data(error.to_string())
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;

    // Catches: ACP drops the missing id or confuses storage root with workspace cwd.
    #[test]
    fn missing_session_refusal_keeps_lookup_identity_in_message_and_data() {
        let session = "00000000-0000-0000-0000-000000000001".parse().unwrap();
        for (root, expected_message, expected_root) in [
            (
                Some(std::path::PathBuf::from("/data/ego/sessions")),
                "session not found: 00000000-0000-0000-0000-000000000001 (store root: /data/ego/sessions)",
                serde_json::json!("/data/ego/sessions"),
            ),
            (
                None,
                "session not found: 00000000-0000-0000-0000-000000000001",
                serde_json::Value::Null,
            ),
        ] {
            let error = lifecycle_error(&LifecycleError::UnknownSession {
                session,
                store_root: root,
            });
            assert_eq!(error.code, ErrorCode::RESOURCE_NOT_FOUND);
            let wire = serde_json::to_value(error).unwrap();
            assert_eq!(wire["message"], expected_message);
            assert_eq!(
                wire["data"],
                serde_json::json!({
                    "sessionId": "00000000-0000-0000-0000-000000000001",
                    "storeRoot": expected_root,
                })
            );
        }
    }
}
