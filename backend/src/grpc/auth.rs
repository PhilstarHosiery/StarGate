//! Opaque session tokens issued by Login and presented on every other RPC as
//! `authorization: Bearer <token>` metadata.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tonic::metadata::MetadataMap;

/// A token that has not been used for this long stops working.
const IDLE_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Identifies a signed-in session without exposing its token.
pub type TokenHash = [u8; 32];

struct Entry {
    user_id: String,
    last_used: Instant,
}

/// Active tokens, keyed by SHA-256 so the raw tokens are never kept. In memory
/// only: a server restart signs everyone out.
#[derive(Default)]
pub struct TokenStore {
    tokens: Mutex<HashMap<TokenHash, Entry>>,
}

impl TokenStore {
    fn lock(&self) -> MutexGuard<'_, HashMap<TokenHash, Entry>> {
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Creates a new token for the user, dropping any expired ones.
    pub fn issue(&self, user_id: &str) -> String {
        let token = hex::encode(rand::random::<[u8; 32]>());
        let now = Instant::now();
        let mut tokens = self.lock();
        tokens.retain(|_, e| !expired(e, now));
        tokens.insert(
            hash(&token),
            Entry {
                user_id: user_id.to_string(),
                last_used: now,
            },
        );
        token
    }

    /// The user the token belongs to, if it is valid. Restarts its idle timer.
    pub fn validate(&self, token: &str) -> Option<String> {
        self.validate_at(token, Instant::now())
    }

    fn validate_at(&self, token: &str, now: Instant) -> Option<String> {
        let key = hash(token);
        let mut tokens = self.lock();
        let entry = tokens.get_mut(&key)?;
        if expired(entry, now) {
            tokens.remove(&key);
            return None;
        }
        entry.last_used = now;
        Some(entry.user_id.clone())
    }

    /// Revokes the user's tokens, except `keep` if given.
    pub fn revoke_user(&self, user_id: &str, keep: Option<TokenHash>) {
        self.lock()
            .retain(|key, e| e.user_id != user_id || Some(*key) == keep);
    }
}

/// The token from an `authorization: Bearer <token>` header.
pub fn bearer_token(metadata: &MetadataMap) -> Option<&str> {
    metadata
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

pub fn hash(token: &str) -> TokenHash {
    Sha256::digest(token.as_bytes()).into()
}

fn expired(entry: &Entry, now: Instant) -> bool {
    now.saturating_duration_since(entry.last_used) > IDLE_TIMEOUT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issued_token_maps_to_its_user() {
        let store = TokenStore::default();
        let a = store.issue("a");
        let b = store.issue("b");
        assert_eq!(store.validate(&a).as_deref(), Some("a"));
        assert_eq!(store.validate(&b).as_deref(), Some("b"));
        assert_eq!(store.validate("a"), None);
        assert_eq!(store.validate(""), None);
    }

    #[test]
    fn token_expires_only_when_idle() {
        let store = TokenStore::default();
        let token = store.issue("a");
        let used = Instant::now() + IDLE_TIMEOUT / 2;
        assert!(store.validate_at(&token, used).is_some());
        // Past the timeout since issue, but not since last use.
        let used = used + IDLE_TIMEOUT;
        assert!(store.validate_at(&token, used).is_some());
        let late = used + IDLE_TIMEOUT + Duration::from_secs(1);
        assert!(store.validate_at(&token, late).is_none());
    }

    #[test]
    fn revoke_user_can_keep_the_current_token() {
        let store = TokenStore::default();
        let current = store.issue("a");
        let other = store.issue("a");
        let b = store.issue("b");
        store.revoke_user("a", Some(hash(&current)));
        assert!(store.validate(&current).is_some());
        assert!(store.validate(&other).is_none());
        store.revoke_user("a", None);
        assert!(store.validate(&current).is_none());
        assert!(store.validate(&b).is_some());
    }
}
