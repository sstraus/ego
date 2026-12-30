//! Pipe-only credential export and secret-free host authentication events.

use super::*;
use std::io::{Read, Seek, SeekFrom};

pub(super) fn error(code: &'static str, message: &'static str) -> AuthError {
    AuthError::Host { code, message }
}

pub(super) fn machine_action(action: crate::cli::AuthAction) -> bool {
    matches!(
        action,
        crate::cli::AuthAction::ProvidersJson
            | crate::cli::AuthAction::LoginJson
            | crate::cli::AuthAction::LogoutJson
            | crate::cli::AuthAction::StatusJson
            | crate::cli::AuthAction::Token
            | crate::cli::AuthAction::Import { json: true, .. }
            | crate::cli::AuthAction::Rename { json: true }
            | crate::cli::AuthAction::RemoveJson
    )
}

pub(super) fn line(value: serde_json::Value) -> String {
    format!("{value}\n")
}

pub(super) fn emit(value: &serde_json::Value) -> Result<(), AuthError> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(line(value.clone()).as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|_| error("output_failed", "could not write authentication JSON"))
}

pub(super) fn error_json(error: &AuthError) -> serde_json::Value {
    let (code, message) = match error {
        AuthError::Host { code, message } => (*code, *message),
        AuthError::ReloginRequired { .. } => (
            "revoked_login",
            "the saved login was revoked; sign in again",
        ),
        AuthError::Temporary {
            cause: oauth::TokenRefusal::Transport(_),
            ..
        } => (
            "refresh_uncertain",
            "refresh delivery is uncertain; sign in again before retrying",
        ),
        AuthError::Temporary { .. } => (
            "temporarily_unavailable",
            "the provider is temporarily unavailable",
        ),
        AuthError::Io { .. } | AuthError::CorruptStore { .. } => {
            ("store_error", "the credential store could not be accessed")
        }
        // Never forward configuration, process stderr or endpoint-controlled prose.
        _ => (
            "auth_failed",
            "authentication failed; check the provider and account selection",
        ),
    };
    serde_json::json!({"type":"error", "error":{"code":code, "message":message}})
}

pub(super) async fn token(
    store: &AuthStore,
    home: &Path,
    config: &ego_core::config::ConfigLayer,
    selected: Option<(&str, &ego_core::config::ConnectionConfig)>,
    cancel: &CancelToken,
) -> Result<String, AuthError> {
    let (id, connection) =
        selected.ok_or_else(|| error("account_not_found", "the selected account is not saved"))?;
    if connection.access == ego_core::config::ConnectionAccess::Key && connection.key_env.is_some()
    {
        return Err(error(
            "external_source",
            "the selected key is owned by an environment source, not the saved credential store",
        ));
    }
    let route = connection_route(connection);
    let key = connection_storage_key(id);
    let mut entry = store.read()?.remove(&key).ok_or_else(|| {
        error(
            "missing_login",
            "the selected account has no saved credential",
        )
    })?;
    if matches!(entry, AuthEntry::Expired) {
        return Err(error(
            "revoked_login",
            "the saved login was revoked; sign in again",
        ));
    }
    if connection.access == ego_core::config::ConnectionAccess::Oauth {
        if !matches!(entry, AuthEntry::OAuth { .. }) {
            return Err(error(
                "credential_kind",
                "the selected account does not contain an OAuth credential",
            ));
        }
        if matches!(
            &entry,
            AuthEntry::OAuth {
                refresh: Some(_),
                ..
            }
        ) {
            let auth = crate::config::auth().map_err(|_| {
                error(
                    "invalid_config",
                    "provider authentication configuration could not be read",
                )
            })?;
            let provider = auth.get(&route);
            let source = connection_refresh_source(
                &route,
                provider.and_then(|row| row.credential_command.as_deref()),
                Some(home),
            );
            let scope = crate::provider_http::CommandHttpScope::online(cancel.clone())
                .await
                .map_err(|_| {
                    error(
                        "network_unavailable",
                        "could not prepare provider authentication transport",
                    )
                })?;
            refresh_connection_at(
                home,
                id,
                &route,
                source,
                provider,
                command_http(&scope).as_ref(),
                &OsCredentialCommand,
                cancel,
                None,
            )
            .await?;
            entry = store
                .read()?
                .remove(&key)
                .ok_or_else(|| error("missing_login", "the selected credential was removed"))?;
        }
    } else if !matches!(entry, AuthEntry::ApiKey { .. }) {
        return Err(error(
            "credential_kind",
            "the selected account does not contain an API key",
        ));
    }
    export(config, id, connection, &route, &entry)
}

fn export(
    config: &ego_core::config::ConfigLayer,
    id: &str,
    connection: &ego_core::config::ConnectionConfig,
    route: &str,
    entry: &AuthEntry,
) -> Result<String, AuthError> {
    if entry.expires().is_some_and(|expires| expires <= now_ms()) {
        return Err(error(
            "expired_login",
            "the saved access token has expired; sign in again",
        ));
    }
    let access = match entry {
        AuthEntry::OAuth { access, .. } => access,
        AuthEntry::ApiKey { key } => key,
        AuthEntry::Expired => {
            return Err(error(
                "revoked_login",
                "the saved login was revoked; sign in again",
            ));
        }
    };
    let access = secret_text(access)
        .map_err(|_| error("invalid_token", "the saved credential is not text"))?;
    if access.is_empty() || access.chars().any(char::is_control) {
        return Err(error(
            "invalid_token",
            "the saved credential is empty or contains control characters",
        ));
    }
    let env = if route == "openai-codex" {
        Some(ego_ai::provider::OPENAI_CODEX_ACCESS_TOKEN_ENV.to_string())
    } else if route == "anthropic" && matches!(entry, AuthEntry::OAuth { .. }) {
        Some("CLAUDE_CODE_OAUTH_TOKEN".into())
    } else {
        environment_var(route)
    };
    Ok(line(
        serde_json::json!({"provider":connection.vendor, "connection":id,
        "account":account_number(config, &connection.vendor, id), "env":env,
        "access_token":access, "expires_at":entry.expires().map(|ms| ms / 1000)}),
    ))
}

const MAX_INPUT_BYTES: usize = 64 * 1024;

pub(super) fn login_flow(id: &str, device: bool) -> Result<(), AuthError> {
    if device {
        return device_flow(id).map(|_| ());
    }
    if oauth::built_in(id).is_some_and(super::providers::supports_browser) {
        Ok(())
    } else {
        Err(error(
            "unsupported_login_flow",
            "this provider has no built-in browser authorization flow; use --device for a supported device flow",
        ))
    }
}

/// Intake completes before any credential or account mutation.
pub(super) async fn stdin_text(cancel: &CancelToken) -> Result<SecretMaterial, AuthError> {
    if std::io::stdin().is_terminal() {
        return Err(error(
            "terminal_stdin",
            "host authentication input requires piped stdin",
        ));
    }
    let mut bytes = Vec::new();
    let mut input = tokio::io::stdin().take((MAX_INPUT_BYTES + 1) as u64);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(error("cancelled", "authentication input cancelled")),
        result = input.read_to_end(&mut bytes) => {
            result.map(|_| ()).map_err(|_| error("input_failed", "could not read authentication stdin"))
        }
    };
    let material = SecretMaterial::from(bytes);
    result?;
    let text = secret_text(&material)
        .map_err(|_| error("invalid_input", "authentication input must be UTF-8"))?;
    if text.len() > MAX_INPUT_BYTES {
        return Err(error(
            "input_too_large",
            "authentication input exceeds 64 KiB",
        ));
    }
    let text = text.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(error(
            "invalid_input",
            "authentication input must be one nonempty line without control characters",
        ));
    }
    Ok(text.to_owned().into())
}

pub(super) fn rename(
    home: &Path,
    id: &str,
    expected: &ego_core::config::ConnectionConfig,
    name: &str,
) -> Result<(), AuthError> {
    use ego_core::config::{UserConfigMutation, UserConfigStore};
    ego_tools::config::OsUserConfigStore::new(
        Arc::new(ego_tools::store::OsIo),
        home.join("config.toml"),
    )
    .mutate(UserConfigMutation::RenameConnection {
        id: id.into(),
        expected: expected.clone(),
        name: name.into(),
    })
    .map_err(|_| {
        error(
            "invalid_account",
            "the account changed or its label is invalid; reload inventory before retrying",
        )
    })?;
    Ok(())
}

pub(super) fn import_access(
    kind: crate::cli::AuthImportKind,
) -> ego_core::config::ConnectionAccess {
    match kind {
        crate::cli::AuthImportKind::ApiKey => ego_core::config::ConnectionAccess::Key,
        crate::cli::AuthImportKind::OauthToken => ego_core::config::ConnectionAccess::Oauth,
    }
}

pub(super) fn validate_import(
    config: &ego_core::config::ConfigLayer,
    route: &str,
    target: Option<&str>,
    kind: crate::cli::AuthImportKind,
    expires_at: Option<u64>,
    name: Option<&str>,
) -> Result<(), AuthError> {
    let access = import_access(kind);
    if !super::providers::supports_import(route, kind) {
        return Err(error(
            "unsupported_credential",
            "this provider route does not support the requested saved credential kind",
        ));
    }
    if expires_at.is_some()
        && (kind == crate::cli::AuthImportKind::ApiKey
            || expires_at
                .and_then(|at| at.checked_mul(1000))
                .is_none_or(|at| at <= now_ms()))
    {
        return Err(error(
            "invalid_expiry",
            "expiry requires an OAuth token and a future Unix timestamp representable in milliseconds",
        ));
    }
    validate_login_target(config, route, target, access)?;
    if let Some(name) = name {
        let connection = ego_core::config::ConnectionConfig {
            name: name.into(),
            vendor: connection_vendor(route).into(),
            access,
            key_env: None,
            azure_resource: None,
        };
        connection
            .validate(target.unwrap_or("new_account"))
            .map_err(|_| {
                error(
                    "invalid_name",
                    "account labels require 1..128 characters without control characters",
                )
            })?;
    }
    Ok(())
}

pub(super) struct ImportRequest<'a> {
    pub route: &'a str,
    pub target: Option<&'a str>,
    pub kind: crate::cli::AuthImportKind,
    pub expires_at: Option<u64>,
    pub name: Option<&'a str>,
}

pub(super) fn import(
    store: &AuthStore,
    home: &Path,
    request: ImportRequest<'_>,
    secret: SecretMaterial,
) -> Result<String, AuthError> {
    let ImportRequest {
        route,
        target,
        kind,
        expires_at,
        name,
    } = request;
    validate_import(
        &connection_layer_at(home)?,
        route,
        target,
        kind,
        expires_at,
        name,
    )?;
    let text =
        secret_text(&secret).map_err(|_| error("invalid_input", "credential must be UTF-8"))?;
    if text.is_empty()
        || text.len() > MAX_INPUT_BYTES
        || text.chars().any(char::is_whitespace)
        || text.chars().any(char::is_control)
    {
        return Err(error(
            "invalid_input",
            "credential must be one nonempty value without whitespace or control characters",
        ));
    }
    let entry = match kind {
        crate::cli::AuthImportKind::ApiKey => {
            if !key_input::valid(secret.expose_secret_bytes()) {
                return Err(error(
                    "invalid_key",
                    "API keys require 8..4096 printable ASCII bytes without whitespace",
                ));
            }
            AuthEntry::ApiKey { key: secret }
        }
        crate::cli::AuthImportKind::OauthToken => AuthEntry::OAuth {
            access: secret,
            refresh: None,
            expires: expires_at.map(|at| at * 1000),
            scope_binding: None,
        },
    };
    publish_credential_named(store, home, route, target, import_access(kind), entry, name)
}

pub(super) fn success(home: &Path, id: &str, json: bool) -> Result<String, AuthError> {
    let config = connection_layer_at(home)?;
    let connection = config.connections.get(id).ok_or_else(|| {
        error(
            "account_not_found",
            "the selected account is no longer saved",
        )
    })?;
    if json {
        Ok(line(
            serde_json::json!({"type":"success", "provider":connection.vendor, "connection":id,
            "account":account_number(&config, &connection.vendor, id), "name":connection.name}),
        ))
    } else {
        Ok(format!(
            "saved {}: {}\n",
            account_label(&config, &connection.vendor, id),
            connection.name
        ))
    }
}

// The existing per-slot lock is also the durable refresh journal. Record only
// a one-way revision, never credential bytes. A process dying after dispatch
// leaves the revision fenced; a new login changes it and supersedes the fence.
fn revision(entry: &AuthEntry) -> String {
    let (access, refresh, expires) = match entry {
        AuthEntry::OAuth {
            access,
            refresh,
            expires,
            ..
        } => (
            ego_core::digest::sha256_hex(access.expose_secret_bytes()),
            refresh
                .as_ref()
                .map(|value| ego_core::digest::sha256_hex(value.expose_secret_bytes())),
            *expires,
        ),
        _ => return String::new(),
    };
    ego_core::digest::sha256_hex(format!("{access}:{refresh:?}:{expires:?}").as_bytes())
}

pub(super) fn begin_refresh(file: &mut File, entry: &AuthEntry) -> Result<(), AuthError> {
    if !matches!(
        entry,
        AuthEntry::OAuth {
            refresh: Some(_),
            ..
        }
    ) {
        return Ok(());
    }
    let mut previous = String::new();
    file.seek(SeekFrom::Start(0))
        .and_then(|_| (&mut *file).take(1024).read_to_string(&mut previous))
        .map_err(|_| error("store_error", "could not read the refresh journal"))?;
    let revision = revision(entry);
    if !previous.is_empty() && previous.trim() == revision {
        return Err(error(
            "refresh_uncertain",
            "an earlier refresh may have rotated this credential; sign in again",
        ));
    }
    write_fence(file, &revision)
}

fn write_fence(file: &mut File, revision: &str) -> Result<(), AuthError> {
    // Sync before the HTTP effect. The lock sidecar remains the same inode.
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.set_len(0))
        .and_then(|()| file.write_all(revision.as_bytes()))
        .and_then(|()| file.sync_all())
        .map_err(|_| error("store_error", "could not persist the refresh journal"))
}

pub(super) fn finish_refresh(file: &mut File) -> Result<(), AuthError> {
    write_fence(file, "")
}

pub(super) fn device_flow(id: &str) -> Result<BuiltInFlow, AuthError> {
    let flow = oauth::built_in(id).ok_or_else(|| {
        error(
            "unsupported_device_flow",
            "this provider has no built-in device flow",
        )
    })?;
    if flow != BuiltInFlow::MiniMax {
        flow.device_authorization_request().map_err(|_| {
            error(
                "unsupported_device_flow",
                "this provider has no built-in device flow",
            )
        })?;
    }
    Ok(flow)
}

pub(super) fn device_challenge(
    provider: &str,
    uri: &str,
    user_code: &str,
    expires_at: u64,
    interval: u64,
) -> serde_json::Value {
    serde_json::json!({"type":"device_code", "provider":provider, "account":null,
        "verification_uri":uri, "user_code":user_code, "expires_at":expires_at, "interval":interval})
}

pub(super) fn check_device_response(response: &oauth::TokenStatus) -> Result<(), AuthError> {
    match response.device_login_refusal() {
        Some(oauth::DeviceLoginRefusal::Expired) => {
            Err(error("expired_login", "device authorization expired"))
        }
        Some(oauth::DeviceLoginRefusal::Denied) => {
            Err(error("denied_login", "device authorization was declined"))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
