//! Persistent clear verdicts in the operator's application directory.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ego_core::turn::SkillReviewCache;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::trust::LockedJsonStore;

const MAX_ENTRIES: usize = 512;
const TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    salt: Option<String>,
    clear: BTreeMap<String, SystemTime>,
}

struct FileCache(LockedJsonStore<Ledger>);

pub(crate) fn for_process(enabled: bool) -> Option<Arc<dyn SkillReviewCache>> {
    enabled
        .then(crate::config::ego_home)
        .flatten()
        .map(|home| Arc::new(FileCache::new(&home)) as Arc<dyn SkillReviewCache>)
}

impl FileCache {
    fn new(home: &Path) -> Self {
        Self(LockedJsonStore::new(home, "skill-review-v1"))
    }

    fn salted_key(salt: &str, key: &str) -> String {
        let mut bytes = salt.as_bytes().to_vec();
        bytes.extend_from_slice(key.as_bytes());
        ego_core::digest::sha256_hex(&bytes)
    }

    fn is_fresh(now: SystemTime, recorded: SystemTime) -> bool {
        now.duration_since(recorded).is_ok_and(|age| age < TTL)
    }

    fn contains_at(&self, key: &str, now: SystemTime) -> bool {
        let Ok(ledger) = self.0.read() else {
            return false;
        };
        ledger.salt.as_deref().is_some_and(|salt| {
            ledger
                .clear
                .get(&Self::salted_key(salt, key))
                .is_some_and(|&recorded| Self::is_fresh(now, recorded))
        })
    }

    fn remember_at(&self, key: &str, now: SystemTime) {
        // A cache failure must not change the result of a live review.
        let _ = self.0.update(|ledger| {
            if ledger.salt.is_none() {
                ledger.clear.clear();
            }
            let salt = ledger
                .salt
                .get_or_insert_with(|| Uuid::new_v4().simple().to_string());
            ledger
                .clear
                .retain(|_, recorded| Self::is_fresh(now, *recorded));
            ledger.clear.insert(Self::salted_key(salt, key), now);
            while ledger.clear.len() > MAX_ENTRIES {
                let oldest = ledger
                    .clear
                    .iter()
                    .min_by_key(|(_, time)| *time)
                    .map(|(key, _)| key.clone())
                    .expect("cache exceeds capacity");
                ledger.clear.remove(&oldest);
            }
        });
    }
}

impl SkillReviewCache for FileCache {
    fn contains_clear(&self, key: &str) -> bool {
        self.contains_at(key, SystemTime::now())
    }

    fn remember_clear(&self, key: &str) {
        self.remember_at(key, SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_review_cache_reopens_but_does_not_share_keys_between_installations() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        FileCache::new(first.path()).remember_clear("same input");
        let reopened = FileCache::new(first.path());
        assert!(reopened.contains_clear("same input"));
        assert!(!reopened.contains_clear("changed input"));
        let independent = FileCache::new(second.path());
        assert!(!independent.contains_clear("same input"));
        independent.remember_clear("same input");
        let a = reopened.0.read().unwrap();
        let b = independent.0.read().unwrap();
        assert_ne!(
            a.clear.first_key_value().unwrap().0,
            b.clear.first_key_value().unwrap().0
        );
        assert!(!a.clear.contains_key("same input"));
    }

    #[test]
    fn skill_review_cache_does_not_reuse_expired_or_future_verdicts() {
        let home = tempfile::tempdir().unwrap();
        let cache = FileCache::new(home.path());
        let now = SystemTime::now();
        cache.remember_at("key", now);
        assert!(cache.contains_at("key", now + Duration::from_secs(29 * 24 * 60 * 60)));
        assert!(!cache.contains_at("key", now + Duration::from_secs(30 * 24 * 60 * 60)));
        assert!(!cache.contains_at("key", now - Duration::from_secs(1)));
    }
}
