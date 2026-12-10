//! The owner's remote MCP skill consents (SEP-2640).
//!
//! A consent binds the server label, its transport fingerprint, the skill's
//! `SKILL.md` URI and the digest over every listed file. A changed file, an
//! added or removed one, or a server label pointed at another transport no
//! longer matches, so ego asks again. "Always" consents live in
//! `$EGO_HOME/mcp-skill-consent.json`, outside every skill discovery root,
//! written under a lock with an atomic rename. Session consents stay in memory
//! and apply only to the same session ID in this process.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use ego_core::event::id::SessionId;
use ego_core::remote_skill::{
    RemoteSkillConsentKey, RemoteSkillConsentScope, RemoteSkillConsentStore,
};
use serde::{Deserialize, Serialize};

use crate::trust::LockedJsonStore;

const STORE_NAME: &str = "mcp-skill-consent";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsentDocument {
    version: u8,
    grants: Vec<RemoteSkillConsentKey>,
}

type SessionGrants = BTreeMap<SessionId, BTreeSet<RemoteSkillConsentKey>>;

/// Keep grants when a turn loop is rebuilt for the same session ID.
fn session_grants() -> &'static Mutex<SessionGrants> {
    static GRANTS: OnceLock<Mutex<SessionGrants>> = OnceLock::new();
    GRANTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub(crate) struct FileRemoteSkillConsent {
    /// Absent when the configuration directory is unknown: then only session
    /// consents exist.
    store: Option<LockedJsonStore<ConsentDocument>>,
}

impl FileRemoteSkillConsent {
    pub(crate) fn new(home: &Path) -> Self {
        Self {
            store: Some(LockedJsonStore::new(home, STORE_NAME)),
        }
    }

    /// The store for this process's ego home, or session-only without one.
    pub(crate) fn for_process() -> std::sync::Arc<dyn RemoteSkillConsentStore> {
        std::sync::Arc::new(Self {
            store: crate::config::ego_home().map(|home| LockedJsonStore::new(&home, STORE_NAME)),
        })
    }

    /// Remove every consent for `server`, or for one skill `uri` of it.
    /// Returns how many persisted and session consents were removed.
    pub(crate) fn revoke(&self, server: &str, uri: Option<&str>) -> Result<usize, String> {
        let matches = |key: &RemoteSkillConsentKey| {
            key.server == server && uri.is_none_or(|uri| key.uri == uri)
        };
        let mut removed = 0;
        if let Ok(mut sessions) = session_grants().lock() {
            sessions.retain(|_, grants| {
                let before = grants.len();
                grants.retain(|key| !matches(key));
                removed += before - grants.len();
                !grants.is_empty()
            });
        }
        let mut persisted = 0;
        let Some(store) = &self.store else {
            return Ok(removed);
        };
        store.update(|document| {
            let before = document.grants.len();
            document.grants.retain(|key| !matches(key));
            persisted = before - document.grants.len();
            document.version = 1;
        })?;
        Ok(removed + persisted)
    }
}

impl RemoteSkillConsentStore for FileRemoteSkillConsent {
    fn granted(&self, session: SessionId, key: &RemoteSkillConsentKey) -> bool {
        if session_grants().lock().is_ok_and(|sessions| {
            sessions
                .get(&session)
                .is_some_and(|grants| grants.contains(key))
        }) {
            return true;
        }
        // An unreadable document grants nothing.
        self.store.as_ref().is_some_and(|store| {
            store
                .read()
                .is_ok_and(|document| document.version == 1 && document.grants.contains(key))
        })
    }

    fn grant(
        &self,
        session: SessionId,
        key: &RemoteSkillConsentKey,
        scope: RemoteSkillConsentScope,
    ) -> Result<(), String> {
        match scope {
            RemoteSkillConsentScope::Session => {
                session_grants()
                    .lock()
                    .map_err(|_| "session consent lock poisoned".to_owned())?
                    .entry(session)
                    .or_default()
                    .insert(key.clone());
                Ok(())
            }
            RemoteSkillConsentScope::Always => self
                .store
                .as_ref()
                .ok_or_else(|| "the ego configuration directory is unavailable".to_owned())?
                .update(|document| {
                    document.version = 1;
                    // A newer version of the same skill replaces the old consent.
                    document.grants.retain(|held| {
                        !(held.server == key.server && held.uri == key.uri) || held == key
                    });
                    if !document.grants.contains(key) {
                        document.grants.push(key.clone());
                    }
                }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(digest: &str) -> RemoteSkillConsentKey {
        RemoteSkillConsentKey {
            server: "docs".into(),
            server_fingerprint: "sha256:fp".into(),
            uri: "skill://release-notes/SKILL.md".into(),
            manifest_digest: digest.into(),
        }
    }

    // Catches: a persisted consent that survives a manifest change, a
    // revocation that leaves a grant usable in any session, or a grant
    // for one server label honoured for a re-pointed transport.
    #[test]
    fn always_consent_binds_the_exact_version_and_revoke_removes_it() {
        let home = tempfile::tempdir().expect("home");
        let session = SessionId::new();
        let other_session = SessionId::new();
        let store = FileRemoteSkillConsent::new(home.path());
        store
            .grant(session, &key("sha256:v1"), RemoteSkillConsentScope::Always)
            .expect("grant");
        assert!(store.granted(session, &key("sha256:v1")));
        assert!(
            !store.granted(session, &key("sha256:v2")),
            "a changed manifest asks again"
        );
        let mut moved = key("sha256:v1");
        moved.server_fingerprint = "sha256:other".into();
        assert!(
            !store.granted(session, &moved),
            "a re-pointed label asks again"
        );
        // A fresh store instance for another session reads the same file.
        assert!(FileRemoteSkillConsent::new(home.path()).granted(other_session, &key("sha256:v1")));
        store
            .grant(session, &key("sha256:v2"), RemoteSkillConsentScope::Always)
            .expect("grant v2");
        assert!(
            !store.granted(session, &key("sha256:v1")),
            "the newer version replaces it"
        );
        for id in [session, other_session] {
            store
                .grant(id, &key("sha256:v1"), RemoteSkillConsentScope::Session)
                .expect("grant session");
        }
        assert_eq!(store.revoke("docs", None).expect("revoke"), 3);
        assert!(!store.granted(session, &key("sha256:v2")));
        assert!(!store.granted(session, &key("sha256:v1")));
        assert!(!store.granted(other_session, &key("sha256:v1")));
    }
}
