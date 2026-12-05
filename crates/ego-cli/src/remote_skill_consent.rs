//! The owner's remote MCP skill consents (SEP-2640).
//!
//! A consent binds the server label, its transport fingerprint, the skill's
//! `SKILL.md` URI and the digest over every listed file. A changed file, an
//! added or removed one, or a server label pointed at another transport no
//! longer matches, so ego asks again. "Always" consents live in
//! `$EGO_HOME/mcp-skill-consent.json`, outside every skill discovery root,
//! written under a lock with an atomic rename; session consents last for this
//! process.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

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

/// Session consents of this process, shared by every turn loop it opens.
fn session_grants() -> &'static Mutex<BTreeSet<RemoteSkillConsentKey>> {
    static GRANTS: OnceLock<Mutex<BTreeSet<RemoteSkillConsentKey>>> = OnceLock::new();
    GRANTS.get_or_init(|| Mutex::new(BTreeSet::new()))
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
        if let Ok(mut session) = session_grants().lock() {
            let before = session.len();
            session.retain(|key| !matches(key));
            removed += before - session.len();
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
    fn granted(&self, key: &RemoteSkillConsentKey) -> bool {
        if session_grants()
            .lock()
            .is_ok_and(|session| session.contains(key))
        {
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
        key: &RemoteSkillConsentKey,
        scope: RemoteSkillConsentScope,
    ) -> Result<(), String> {
        match scope {
            RemoteSkillConsentScope::Session => {
                session_grants()
                    .lock()
                    .map_err(|_| "session consent lock poisoned".to_owned())?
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
    // revocation that leaves the grant usable, or a grant for one server
    // label honoured for a re-pointed transport.
    #[test]
    fn always_consent_binds_the_exact_version_and_revoke_removes_it() {
        let home = tempfile::tempdir().expect("home");
        let store = FileRemoteSkillConsent::new(home.path());
        store
            .grant(&key("sha256:v1"), RemoteSkillConsentScope::Always)
            .expect("grant");
        assert!(store.granted(&key("sha256:v1")));
        assert!(
            !store.granted(&key("sha256:v2")),
            "a changed manifest asks again"
        );
        let mut moved = key("sha256:v1");
        moved.server_fingerprint = "sha256:other".into();
        assert!(!store.granted(&moved), "a re-pointed label asks again");
        // A fresh store instance reads the same file.
        assert!(FileRemoteSkillConsent::new(home.path()).granted(&key("sha256:v1")));
        store
            .grant(&key("sha256:v2"), RemoteSkillConsentScope::Always)
            .expect("grant v2");
        assert!(
            !store.granted(&key("sha256:v1")),
            "the newer version replaces it"
        );
        assert_eq!(store.revoke("docs", None).expect("revoke"), 1);
        assert!(!store.granted(&key("sha256:v2")));
    }
}
