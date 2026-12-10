//! Credential adapters for the core-owned credential-store port.

pub mod file;

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ego_core::credentials::{
    CredentialKey, CredentialRemoval, CredentialStore, CredentialStoreError,
    CredentialStoreErrorKind, CredentialStoreOperation, SecretMaterial,
};
use ego_core::suspension::{ContinuationError, ResumeKeySource};
use ego_core::turn::{
    GenerationPolicyCaptureStore, GenerationPolicyCaptureStoreError,
    GenerationPolicyCaptureStoreErrorKind, GenerationPolicyCaptureStoreOperation,
    GenerationPolicyDigest, GenerationPolicySnapshot,
};
use fd_lock::RwLock;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

const SERVICE: &str = "ego";
const OAUTH_USER_PREFIX: &str = "mcp/oauth/v1/";
const OAUTH_ENVELOPE_MAGIC: &[u8; 8] = b"EGO-MCP\0";
const OAUTH_ENVELOPE_VERSION: u8 = 1;
const CAPTURE_USER_PREFIX: &str = "mcp/generation-policy-capture/v2/";
const CAPTURE_KEY_DOMAIN: &[u8] = b"ego:generation-policy-capture-key:v2";
const CAPTURE_ENVELOPE_MAGIC: &[u8; 8] = b"EGO-GPC\0";
const CAPTURE_ENVELOPE_VERSION: u8 = 2;
const RESUME_USER: &str = "mcp/resume/v1";
const RESUME_LOCK: &str = "mcp-resume-key.lock";

/// The closed failure surface exposed by a credential backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialBackendError {
    NoEntry,
    Invalid,
    TooLong,
    Ambiguous,
    BadEncoding,
    BadDataFormat,
    BadStoreFormat,
    NotSupportedByStore,
    PlatformFailure,
    NoStorageAccess,
    NoDefaultStore,
    /// An unknown or future backend failure.
    Unavailable,
}

impl std::fmt::Display for CredentialBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoEntry => "credential entry absent",
            Self::Invalid | Self::TooLong => "credential request invalid",
            Self::Ambiguous => "credential entry ambiguous",
            Self::BadEncoding | Self::BadDataFormat | Self::BadStoreFormat => {
                "credential data corrupt"
            }
            Self::NotSupportedByStore => "credential operation unsupported",
            Self::PlatformFailure
            | Self::NoStorageAccess
            | Self::NoDefaultStore
            | Self::Unavailable => "credential store unavailable",
        })
    }
}

impl std::error::Error for CredentialBackendError {}

/// Minimal binary-secret operations required by the credential adapter.
pub trait CredentialBackend: Send + Sync {
    fn get(&self, service: &str, user: &str) -> Result<Option<Vec<u8>>, CredentialBackendError>;
    fn put(&self, service: &str, user: &str, value: Vec<u8>) -> Result<(), CredentialBackendError>;
    fn delete(&self, service: &str, user: &str) -> Result<bool, CredentialBackendError>;
}

/// One selected backend for all durable MCP secrets in this process.
#[derive(Debug, Clone)]
pub enum SelectedCredentialBackend {
    File(file::FileCredentialBackend),
    Native(NativeKeyringBackend),
    /// An invalid process-level selection refuses credential operations.
    InvalidSelection,
}

impl SelectedCredentialBackend {
    /// Explicit native opt-in. Never fall back to a different backend on error.
    pub fn from_environment(root: impl AsRef<Path>) -> Result<Self, &'static str> {
        Self::from_environment_in(Some(root.as_ref()))
    }

    /// As `from_environment`, for a caller whose root may be unresolved. The
    /// file backend refuses a missing root instead of using a cwd-relative one.
    pub fn from_environment_in(root: Option<&Path>) -> Result<Self, &'static str> {
        let setting = std::env::var("EGO_CREDENTIAL_BACKEND");
        match setting {
            Ok(ref value) => Self::from_setting(root, Some(value)),
            Err(std::env::VarError::NotPresent) => Self::from_setting(root, None),
            Err(_) => Err("EGO_CREDENTIAL_BACKEND must be `file` or `native`"),
        }
    }

    fn from_setting(root: Option<&Path>, setting: Option<&str>) -> Result<Self, &'static str> {
        match setting {
            Some("native") => Ok(Self::Native(NativeKeyringBackend)),
            None | Some("file") => root
                .map(|root| Self::File(file::FileCredentialBackend::new(root)))
                .ok_or("the file credential backend needs EGO_HOME or HOME"),
            _ => Err("EGO_CREDENTIAL_BACKEND must be `file` or `native`"),
        }
    }
}

impl CredentialBackend for SelectedCredentialBackend {
    fn get(&self, service: &str, user: &str) -> Result<Option<Vec<u8>>, CredentialBackendError> {
        match self {
            Self::File(backend) => backend.get(service, user),
            Self::Native(backend) => backend.get(service, user),
            Self::InvalidSelection => Err(CredentialBackendError::Invalid),
        }
    }

    fn put(&self, service: &str, user: &str, value: Vec<u8>) -> Result<(), CredentialBackendError> {
        match self {
            Self::File(backend) => backend.put(service, user, value),
            Self::Native(backend) => backend.put(service, user, value),
            Self::InvalidSelection => Err(CredentialBackendError::Invalid),
        }
    }

    fn delete(&self, service: &str, user: &str) -> Result<bool, CredentialBackendError> {
        match self {
            Self::File(backend) => backend.delete(service, user),
            Self::Native(backend) => backend.delete(service, user),
            Self::InvalidSelection => Err(CredentialBackendError::Invalid),
        }
    }
}

#[cfg(test)]
mod backend_selection_tests {
    use super::*;

    // Catches a default that silently uses the native store or accepts unknown selectors.
    #[test]
    fn file_is_default_and_native_requires_explicit_selection() {
        assert!(matches!(
            SelectedCredentialBackend::from_setting(Some(Path::new("unused")), None),
            Ok(SelectedCredentialBackend::File(_))
        ));
        assert!(matches!(
            SelectedCredentialBackend::from_setting(None, Some("native")),
            Ok(SelectedCredentialBackend::Native(_))
        ));
        assert!(
            SelectedCredentialBackend::from_setting(Some(Path::new("unused")), Some("other"))
                .is_err()
        );
        // Catches a no-HOME process falling back to a cwd-relative `secrets` directory.
        assert!(SelectedCredentialBackend::from_setting(None, None).is_err());
        assert!(SelectedCredentialBackend::from_setting(None, Some("file")).is_err());
        assert_eq!(
            SelectedCredentialBackend::InvalidSelection.get("ego", "user"),
            Err(CredentialBackendError::Invalid)
        );
    }
}

// This programmatic override is absent from release builds, even with all
// features. Only a dedicated test process installs it before CLI composition.
#[cfg(all(feature = "test-support", debug_assertions))]
static TEST_CREDENTIAL_BACKEND: std::sync::OnceLock<Arc<dyn CredentialBackend>> =
    std::sync::OnceLock::new();

#[cfg(all(feature = "test-support", debug_assertions))]
pub fn install_test_credential_backend(
    backend: Arc<dyn CredentialBackend>,
) -> Result<(), Arc<dyn CredentialBackend>> {
    TEST_CREDENTIAL_BACKEND.set(backend)
}

/// Platform-selected `keyring` v1 binary-secret backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeKeyringBackend;

impl CredentialBackend for NativeKeyringBackend {
    fn get(&self, service: &str, user: &str) -> Result<Option<Vec<u8>>, CredentialBackendError> {
        #[cfg(all(feature = "test-support", debug_assertions))]
        if let Some(backend) = TEST_CREDENTIAL_BACKEND.get() {
            return backend.get(service, user);
        }
        let entry = keyring::Entry::new(service, user).map_err(map_keyring_error)?;
        match entry.get_secret() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_keyring_error(error)),
        }
    }

    fn put(
        &self,
        service: &str,
        user: &str,
        mut value: Vec<u8>,
    ) -> Result<(), CredentialBackendError> {
        #[cfg(all(feature = "test-support", debug_assertions))]
        if let Some(backend) = TEST_CREDENTIAL_BACKEND.get() {
            return backend.put(service, user, value);
        }
        let result = match keyring::Entry::new(service, user) {
            Ok(entry) => entry.set_secret(&value),
            Err(error) => Err(error),
        };
        value.zeroize();
        result.map_err(map_keyring_error)
    }

    fn delete(&self, service: &str, user: &str) -> Result<bool, CredentialBackendError> {
        #[cfg(all(feature = "test-support", debug_assertions))]
        if let Some(backend) = TEST_CREDENTIAL_BACKEND.get() {
            return backend.delete(service, user);
        }
        let entry = keyring::Entry::new(service, user).map_err(map_keyring_error)?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(error) => Err(map_keyring_error(error)),
        }
    }
}

fn map_keyring_error(error: keyring::Error) -> CredentialBackendError {
    match error {
        keyring::Error::NoEntry => CredentialBackendError::NoEntry,
        keyring::Error::Invalid(_, _) => CredentialBackendError::Invalid,
        keyring::Error::TooLong(_, _) => CredentialBackendError::TooLong,
        keyring::Error::Ambiguous(_) => CredentialBackendError::Ambiguous,
        keyring::Error::BadEncoding(mut bytes) => {
            bytes.zeroize();
            CredentialBackendError::BadEncoding
        }
        keyring::Error::BadDataFormat(mut bytes, _) => {
            bytes.zeroize();
            CredentialBackendError::BadDataFormat
        }
        keyring::Error::BadStoreFormat(mut format) => {
            format.zeroize();
            CredentialBackendError::BadStoreFormat
        }
        keyring::Error::NotSupportedByStore(_) => CredentialBackendError::NotSupportedByStore,
        keyring::Error::PlatformFailure(_) => CredentialBackendError::PlatformFailure,
        keyring::Error::NoStorageAccess(_) => CredentialBackendError::NoStorageAccess,
        keyring::Error::NoDefaultStore => CredentialBackendError::NoDefaultStore,
        _ => CredentialBackendError::Unavailable,
    }
}

/// One-entry-per-binding adapter over an injected credential backend.
pub struct OsCredentialStore<B = NativeKeyringBackend> {
    backend: B,
}

impl<B> OsCredentialStore<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }
}

impl Default for OsCredentialStore<NativeKeyringBackend> {
    fn default() -> Self {
        Self::new(NativeKeyringBackend)
    }
}

/// Native confidential storage for generation policy captures.
pub struct OsGenerationPolicyCaptureStore<B = NativeKeyringBackend> {
    backend: B,
}

impl<B> OsGenerationPolicyCaptureStore<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }
}

impl Default for OsGenerationPolicyCaptureStore<NativeKeyringBackend> {
    fn default() -> Self {
        Self::new(NativeKeyringBackend)
    }
}

/// Stable machine resume key stored in the native credential backend.
pub struct OsResumeKey<B = NativeKeyringBackend> {
    backend: B,
    lock_path: PathBuf,
}

/// A resume key scoped to a session whose continuation journal is disposable.
pub struct SessionResumeKey {
    key: Zeroizing<[u8; 32]>,
}

impl SessionResumeKey {
    pub fn generate() -> Result<Self, ContinuationError> {
        let mut key = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut *key).map_err(|_| resume_key_unavailable())?;
        Ok(Self { key })
    }
}

impl ResumeKeySource for SessionResumeKey {
    fn resume_key(&self) -> Result<Arc<[u8]>, ContinuationError> {
        Ok(Arc::from(self.key.as_slice()))
    }
}

impl OsResumeKey<NativeKeyringBackend> {
    pub fn open(root: impl AsRef<Path>) -> Self {
        Self::new(NativeKeyringBackend, root.as_ref().join(RESUME_LOCK))
    }
}

impl<B> OsResumeKey<B> {
    pub fn new(backend: B, lock_path: impl Into<PathBuf>) -> Self {
        Self {
            backend,
            lock_path: lock_path.into(),
        }
    }
}

impl<B> ResumeKeySource for OsResumeKey<B>
where
    B: CredentialBackend,
{
    fn resume_key(&self) -> Result<Arc<[u8]>, ContinuationError> {
        if let Some(parent) = self.lock_path.parent() {
            fs::create_dir_all(parent).map_err(|_| resume_key_unavailable())?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock_path)
            .map_err(|_| resume_key_unavailable())?;
        let mut lock = RwLock::new(file);
        let _guard = lock.write().map_err(|_| resume_key_unavailable())?;
        match self
            .backend
            .get(SERVICE, RESUME_USER)
            .map_err(|_| resume_key_unavailable())?
        {
            Some(key) => resume_key_bytes(key),
            None => {
                let mut key = [0_u8; 32];
                getrandom::fill(&mut key).map_err(|_| resume_key_unavailable())?;
                self.backend
                    .put(SERVICE, RESUME_USER, key.to_vec())
                    .map_err(|_| resume_key_unavailable())?;
                let stored = self
                    .backend
                    .get(SERVICE, RESUME_USER)
                    .map_err(|_| resume_key_unavailable())?
                    .ok_or_else(resume_key_unavailable)?;
                key.zeroize();
                resume_key_bytes(stored)
            }
        }
    }
}

fn resume_key_bytes(mut key: Vec<u8>) -> Result<Arc<[u8]>, ContinuationError> {
    if key.len() != 32 {
        key.zeroize();
        return Err(ContinuationError::Corrupt(
            "native resume key has invalid length".to_owned(),
        ));
    }
    let shared: Arc<[u8]> = Arc::from(key.as_slice());
    key.zeroize();
    Ok(shared)
}

fn resume_key_unavailable() -> ContinuationError {
    ContinuationError::Unavailable("native resume key is unavailable".to_owned())
}

impl<B> GenerationPolicyCaptureStore for OsGenerationPolicyCaptureStore<B>
where
    B: CredentialBackend,
{
    fn store(
        &self,
        id: &str,
        snapshot: Arc<GenerationPolicySnapshot>,
    ) -> Result<(), GenerationPolicyCaptureStoreError> {
        let digest = snapshot.digest();
        let canonical_key = Zeroizing::new(capture_key(id, &digest));
        let user = user_for(CAPTURE_USER_PREFIX, &canonical_key);
        let confidential = snapshot.encode_confidential();
        match self.backend.get(SERVICE, &user) {
            Ok(Some(existing)) => {
                let existing = Zeroizing::new(existing);
                let (stored, canonical) =
                    decode_capture_entry(&canonical_key, &existing).map_err(|kind| {
                        capture_error(GenerationPolicyCaptureStoreOperation::Store, kind)
                    })?;
                if stored.digest() != digest {
                    return Err(capture_error(
                        GenerationPolicyCaptureStoreOperation::Store,
                        GenerationPolicyCaptureStoreErrorKind::DigestMismatch,
                    ));
                }
                if canonical != confidential.expose_secret_bytes() {
                    return Err(capture_error(
                        GenerationPolicyCaptureStoreOperation::Store,
                        GenerationPolicyCaptureStoreErrorKind::Corrupt,
                    ));
                }
                return Ok(());
            }
            Ok(None) | Err(CredentialBackendError::NoEntry) => {}
            Err(error) => {
                return Err(capture_backend_error(
                    GenerationPolicyCaptureStoreOperation::Store,
                    error,
                    false,
                ));
            }
        }

        let envelope = encode_envelope(
            CAPTURE_ENVELOPE_MAGIC,
            CAPTURE_ENVELOPE_VERSION,
            &canonical_key,
            confidential.expose_secret_bytes(),
        )
        .ok_or_else(|| {
            capture_error(
                GenerationPolicyCaptureStoreOperation::Store,
                GenerationPolicyCaptureStoreErrorKind::CapacityExceeded,
            )
        })?;
        self.backend.put(SERVICE, &user, envelope).map_err(|error| {
            capture_backend_error(GenerationPolicyCaptureStoreOperation::Store, error, true)
        })
    }

    fn load(
        &self,
        id: &str,
        expected: &GenerationPolicyDigest,
    ) -> Result<Arc<GenerationPolicySnapshot>, GenerationPolicyCaptureStoreError> {
        let canonical_key = Zeroizing::new(capture_key(id, expected));
        let user = user_for(CAPTURE_USER_PREFIX, &canonical_key);
        let envelope = match self.backend.get(SERVICE, &user) {
            Ok(Some(envelope)) => envelope,
            Ok(None) | Err(CredentialBackendError::NoEntry) => {
                return Err(capture_error(
                    GenerationPolicyCaptureStoreOperation::Load,
                    GenerationPolicyCaptureStoreErrorKind::Missing,
                ));
            }
            Err(error) => {
                return Err(capture_backend_error(
                    GenerationPolicyCaptureStoreOperation::Load,
                    error,
                    false,
                ));
            }
        };
        let envelope = Zeroizing::new(envelope);
        let (snapshot, _) = decode_capture_entry(&canonical_key, &envelope)
            .map_err(|kind| capture_error(GenerationPolicyCaptureStoreOperation::Load, kind))?;
        let snapshot = Arc::new(snapshot);
        if snapshot.digest() != expected.clone() {
            return Err(capture_error(
                GenerationPolicyCaptureStoreOperation::Load,
                GenerationPolicyCaptureStoreErrorKind::DigestMismatch,
            ));
        }
        Ok(snapshot)
    }

    fn delete(
        &self,
        id: &str,
        expected: &GenerationPolicyDigest,
    ) -> Result<(), GenerationPolicyCaptureStoreError> {
        let canonical_key = Zeroizing::new(capture_key(id, expected));
        let user = user_for(CAPTURE_USER_PREFIX, &canonical_key);
        let envelope = match self.backend.get(SERVICE, &user) {
            Ok(Some(envelope)) => envelope,
            Ok(None) | Err(CredentialBackendError::NoEntry) => return Ok(()),
            Err(error) => {
                return Err(capture_backend_error(
                    GenerationPolicyCaptureStoreOperation::Delete,
                    error,
                    false,
                ));
            }
        };
        let envelope = Zeroizing::new(envelope);
        let (snapshot, _) = decode_capture_entry(&canonical_key, &envelope)
            .map_err(|kind| capture_error(GenerationPolicyCaptureStoreOperation::Delete, kind))?;
        if snapshot.digest() != expected.clone() {
            return Err(capture_error(
                GenerationPolicyCaptureStoreOperation::Delete,
                GenerationPolicyCaptureStoreErrorKind::DigestMismatch,
            ));
        }
        match self.backend.delete(SERVICE, &user) {
            Ok(_) | Err(CredentialBackendError::NoEntry) => Ok(()),
            Err(error) => Err(capture_backend_error(
                GenerationPolicyCaptureStoreOperation::Delete,
                error,
                false,
            )),
        }
    }
}

impl<B> CredentialStore for OsCredentialStore<B>
where
    B: CredentialBackend,
{
    fn get(&self, key: &CredentialKey) -> Result<Option<SecretMaterial>, CredentialStoreError> {
        let canonical_key = key.canonical_bytes();
        let user = user_for(OAUTH_USER_PREFIX, &canonical_key);
        let Some(envelope) = self
            .backend
            .get(SERVICE, &user)
            .or_else(|error| match error {
                CredentialBackendError::NoEntry => Ok(None),
                error => Err(backend_error(CredentialStoreOperation::Get, error)),
            })?
        else {
            return Ok(None);
        };
        let envelope = Zeroizing::new(envelope);
        let secret = decode_envelope(
            OAUTH_ENVELOPE_MAGIC,
            OAUTH_ENVELOPE_VERSION,
            &canonical_key,
            &envelope,
        )
        .map_err(|error| envelope_error(CredentialStoreOperation::Get, error.credential_kind()))?;
        Ok(Some(SecretMaterial::new(secret.to_vec())))
    }

    fn put(&self, key: &CredentialKey, value: SecretMaterial) -> Result<(), CredentialStoreError> {
        let canonical_key = key.canonical_bytes();
        let user = user_for(OAUTH_USER_PREFIX, &canonical_key);
        if let Some(existing) = self
            .backend
            .get(SERVICE, &user)
            .map_err(|error| backend_error(CredentialStoreOperation::Put, error))?
        {
            let existing = Zeroizing::new(existing);
            decode_envelope(
                OAUTH_ENVELOPE_MAGIC,
                OAUTH_ENVELOPE_VERSION,
                &canonical_key,
                &existing,
            )
            .map_err(|error| {
                envelope_error(CredentialStoreOperation::Put, error.credential_kind())
            })?;
        }
        let envelope = encode_envelope(
            OAUTH_ENVELOPE_MAGIC,
            OAUTH_ENVELOPE_VERSION,
            &canonical_key,
            value.expose_secret_bytes(),
        )
        .ok_or_else(|| {
            CredentialStoreError::new(
                CredentialStoreOperation::Put,
                CredentialStoreErrorKind::Invalid,
            )
        })?;
        self.backend
            .put(SERVICE, &user, envelope)
            .map_err(|error| backend_error(CredentialStoreOperation::Put, error))
    }

    fn delete(&self, key: &CredentialKey) -> Result<CredentialRemoval, CredentialStoreError> {
        let canonical_key = key.canonical_bytes();
        let user = user_for(OAUTH_USER_PREFIX, &canonical_key);
        let Some(envelope) = self
            .backend
            .get(SERVICE, &user)
            .or_else(|error| match error {
                CredentialBackendError::NoEntry => Ok(None),
                error => Err(backend_error(CredentialStoreOperation::Delete, error)),
            })?
        else {
            return Ok(CredentialRemoval::Absent);
        };
        let envelope = Zeroizing::new(envelope);
        decode_envelope(
            OAUTH_ENVELOPE_MAGIC,
            OAUTH_ENVELOPE_VERSION,
            &canonical_key,
            &envelope,
        )
        .map_err(|error| {
            envelope_error(CredentialStoreOperation::Delete, error.credential_kind())
        })?;
        self.backend.delete(SERVICE, &user).map_or_else(
            |error| match error {
                CredentialBackendError::NoEntry => Ok(CredentialRemoval::Absent),
                error => Err(backend_error(CredentialStoreOperation::Delete, error)),
            },
            |removed| {
                Ok(if removed {
                    CredentialRemoval::Removed
                } else {
                    CredentialRemoval::Absent
                })
            },
        )
    }
}

fn backend_error(
    operation: CredentialStoreOperation,
    error: CredentialBackendError,
) -> CredentialStoreError {
    let kind = match error {
        CredentialBackendError::Invalid | CredentialBackendError::TooLong => {
            CredentialStoreErrorKind::Invalid
        }
        CredentialBackendError::Ambiguous => CredentialStoreErrorKind::Ambiguous,
        CredentialBackendError::BadEncoding
        | CredentialBackendError::BadDataFormat
        | CredentialBackendError::BadStoreFormat => CredentialStoreErrorKind::Corrupt,
        CredentialBackendError::NotSupportedByStore => CredentialStoreErrorKind::Unsupported,
        CredentialBackendError::NoEntry
        | CredentialBackendError::PlatformFailure
        | CredentialBackendError::NoStorageAccess
        | CredentialBackendError::NoDefaultStore
        | CredentialBackendError::Unavailable => CredentialStoreErrorKind::Unavailable,
    };
    CredentialStoreError::new(operation, kind)
}

fn envelope_error(
    operation: CredentialStoreOperation,
    kind: CredentialStoreErrorKind,
) -> CredentialStoreError {
    CredentialStoreError::new(operation, kind)
}

fn capture_backend_error(
    operation: GenerationPolicyCaptureStoreOperation,
    error: CredentialBackendError,
    capacity_on_too_long: bool,
) -> GenerationPolicyCaptureStoreError {
    let kind = match error {
        CredentialBackendError::TooLong if capacity_on_too_long => {
            GenerationPolicyCaptureStoreErrorKind::CapacityExceeded
        }
        CredentialBackendError::BadEncoding
        | CredentialBackendError::BadDataFormat
        | CredentialBackendError::BadStoreFormat => GenerationPolicyCaptureStoreErrorKind::Corrupt,
        CredentialBackendError::NoEntry
        | CredentialBackendError::Invalid
        | CredentialBackendError::TooLong
        | CredentialBackendError::Ambiguous
        | CredentialBackendError::NotSupportedByStore
        | CredentialBackendError::PlatformFailure
        | CredentialBackendError::NoStorageAccess
        | CredentialBackendError::NoDefaultStore
        | CredentialBackendError::Unavailable => GenerationPolicyCaptureStoreErrorKind::Unavailable,
    };
    capture_error(operation, kind)
}

fn capture_error(
    operation: GenerationPolicyCaptureStoreOperation,
    kind: GenerationPolicyCaptureStoreErrorKind,
) -> GenerationPolicyCaptureStoreError {
    GenerationPolicyCaptureStoreError::new(operation, kind)
}

fn capture_key(id: &str, digest: &GenerationPolicyDigest) -> Vec<u8> {
    let mut key = Vec::new();
    push_capture_key_field(&mut key, 0, CAPTURE_KEY_DOMAIN);
    push_capture_key_field(&mut key, 1, id.as_bytes());
    let digest = String::from(digest.clone());
    push_capture_key_field(&mut key, 2, digest.as_bytes());
    key
}

fn push_capture_key_field(key: &mut Vec<u8>, tag: u8, value: &[u8]) {
    key.push(tag);
    key.extend_from_slice(&(value.len() as u64).to_be_bytes());
    key.extend_from_slice(value);
}

fn decode_capture_entry<'a>(
    canonical_key: &[u8],
    envelope: &'a [u8],
) -> Result<(GenerationPolicySnapshot, &'a [u8]), GenerationPolicyCaptureStoreErrorKind> {
    let encoded = decode_envelope(
        CAPTURE_ENVELOPE_MAGIC,
        CAPTURE_ENVELOPE_VERSION,
        canonical_key,
        envelope,
    )
    .map_err(|_| GenerationPolicyCaptureStoreErrorKind::Corrupt)?;
    let confidential = SecretMaterial::new(encoded.to_vec());
    let snapshot = GenerationPolicySnapshot::decode_confidential(&confidential)
        .map_err(|_| GenerationPolicyCaptureStoreErrorKind::Corrupt)?;
    Ok((snapshot, encoded))
}

fn user_for(prefix: &str, canonical_key: &[u8]) -> String {
    let digest = Sha256::digest(canonical_key);
    let mut user = String::with_capacity(prefix.len() + digest.len() * 2);
    user.push_str(prefix);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        user.push(HEX[usize::from(byte >> 4)] as char);
        user.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    user
}

fn encode_envelope(
    magic: &[u8; 8],
    version: u8,
    canonical_key: &[u8],
    secret: &[u8],
) -> Option<Vec<u8>> {
    let key_len = u32::try_from(canonical_key.len()).ok()?;
    let secret_len = u32::try_from(secret.len()).ok()?;
    let mut envelope =
        Vec::with_capacity(magic.len() + 1 + 4 + canonical_key.len() + 4 + secret.len());
    envelope.extend_from_slice(magic);
    envelope.push(version);
    envelope.extend_from_slice(&key_len.to_be_bytes());
    envelope.extend_from_slice(canonical_key);
    envelope.extend_from_slice(&secret_len.to_be_bytes());
    envelope.extend_from_slice(secret);
    Some(envelope)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvelopeError {
    Corrupt,
    UnsupportedVersion,
    Collision,
}

impl EnvelopeError {
    fn credential_kind(self) -> CredentialStoreErrorKind {
        match self {
            Self::Corrupt => CredentialStoreErrorKind::Corrupt,
            Self::UnsupportedVersion => CredentialStoreErrorKind::UnsupportedVersion,
            Self::Collision => CredentialStoreErrorKind::Collision,
        }
    }
}

fn decode_envelope<'a>(
    magic: &[u8; 8],
    expected_version: u8,
    expected_key: &[u8],
    envelope: &'a [u8],
) -> Result<&'a [u8], EnvelopeError> {
    let Some(rest) = envelope.strip_prefix(magic) else {
        return Err(EnvelopeError::Corrupt);
    };
    let Some((&version, mut rest)) = rest.split_first() else {
        return Err(EnvelopeError::Corrupt);
    };
    if version != expected_version {
        return Err(EnvelopeError::UnsupportedVersion);
    }
    let key_len = take_u32(&mut rest)?;
    let stored_key = take_bytes(&mut rest, key_len)?;
    let secret_len = take_u32(&mut rest)?;
    let secret = take_bytes(&mut rest, secret_len)?;
    if !rest.is_empty() {
        return Err(EnvelopeError::Corrupt);
    }
    if stored_key != expected_key {
        return Err(EnvelopeError::Collision);
    }
    Ok(secret)
}

fn take_u32(bytes: &mut &[u8]) -> Result<usize, EnvelopeError> {
    let raw = take_bytes(bytes, 4)?;
    let raw: [u8; 4] = raw.try_into().map_err(|_| EnvelopeError::Corrupt)?;
    Ok(u32::from_be_bytes(raw) as usize)
}

fn take_bytes<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], EnvelopeError> {
    if bytes.len() < len {
        return Err(EnvelopeError::Corrupt);
    }
    let (taken, rest) = bytes.split_at(len);
    *bytes = rest;
    Ok(taken)
}
