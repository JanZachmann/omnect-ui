use actix_web::cookie::Key;
use anyhow::Result;
use jsonwebtoken::{
    Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode, get_current_timestamp,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::watch;

const TOKEN_SUBJECT: &str = "omnect-ui";
const TOKEN_EXPIRE_HOURS: u64 = 2;
const TOKEN_TIME_TOLERANCE_SECS: u64 = 15 * 60;

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    sub: String,
    iat: u64,
    exp: u64,
}

/// Centralized token management for session tokens
///
/// Handles creation and verification of JWT tokens used for:
/// - Session authentication
///
/// This struct is cheap to clone (uses Arc internally) and can be safely
/// shared across threads and added to application data. All clones share
/// one signing key, so `rotate` ends the tokens of every clone.
#[derive(Clone)]
pub struct TokenManager {
    key: watch::Sender<SigningKey>,
}

/// Snapshot of the signing key at one point in time
///
/// A token signed with a snapshot taken before `TokenManager::rotate` is
/// invalid. A handler signs with the snapshot that authenticated its
/// request, so a rotation during the request cannot give it a valid token.
#[derive(Clone, PartialEq, Eq)]
pub struct SigningKey(Arc<[u8]>);

impl TokenManager {
    /// Create a new `TokenManager`
    ///
    /// # Arguments
    /// * `secret` - Secret key for HMAC-SHA256 signing
    #[cfg(test)]
    #[must_use]
    pub fn new(secret: &str) -> Self {
        Self {
            key: watch::Sender::new(SigningKey(secret.as_bytes().into())),
        }
    }

    /// Create a new `TokenManager` with a random signing key
    #[must_use]
    pub fn random() -> Self {
        Self {
            key: watch::Sender::new(SigningKey::random()),
        }
    }

    #[must_use]
    pub fn signing_key(&self) -> SigningKey {
        self.key.borrow().clone()
    }

    /// Replace the signing key with a random one, which ends all issued tokens
    pub fn rotate(&self) {
        self.key.send_replace(SigningKey::random());
    }

    /// Wait until the signing key is no longer `key`, so a token signed with
    /// it has become invalid. Returns at once if the key changed already.
    pub async fn wait_for_rotation(&self, key: &SigningKey) {
        let mut rx = self.key.subscribe();
        // The sender lives in `self`, so the channel cannot close here
        let _ = rx.wait_for(|current| current != key).await;
    }

    #[must_use]
    pub fn verify_token(&self, token: &str) -> bool {
        self.signing_key().verify_token(token)
    }
}

impl SigningKey {
    fn random() -> Self {
        Self(Key::generate().master().into())
    }

    /// Create a new token with the configured expiration and subject
    ///
    /// Returns a signed JWT token string
    pub fn create_token(&self) -> Result<String> {
        let iat = get_current_timestamp();
        let exp = iat + TOKEN_EXPIRE_HOURS * 3600;

        let claims = Claims {
            sub: TOKEN_SUBJECT.to_string(),
            iat,
            exp,
        };

        EncodingKey::from_secret(&self.0)
            .and_then(|key| encode(&Header::default(), &claims, &key))
            .map_err(|e| anyhow::anyhow!("failed to create token: {e:#}"))
    }

    /// Verify a token and check if it's valid
    ///
    /// Validates:
    /// - Signature
    /// - Expiration (with configurable time tolerance)
    /// - Required subject claim
    ///
    /// Returns true if token is valid, false otherwise
    #[must_use]
    pub fn verify_token(&self, token: &str) -> bool {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = TOKEN_TIME_TOLERANCE_SECS;
        validation.sub = Some(TOKEN_SUBJECT.to_string());
        validation.validate_exp = true;

        DecodingKey::from_secret(&self.0)
            .and_then(|key| decode::<Claims>(token, &key, &validation))
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_and_verify_token() {
        let manager = TokenManager::new("test-secret-key!");
        let token = manager
            .signing_key()
            .create_token()
            .expect("should create token");

        assert_ne!(token, "");
        assert!(manager.verify_token(&token));
    }

    #[test]
    fn test_verify_invalid_token() {
        let manager = TokenManager::new("test-secret-key!");

        assert!(!manager.verify_token("invalid.token.here"));
        assert!(!manager.verify_token(""));
    }

    #[test]
    fn test_verify_token_wrong_secret() {
        let manager1 = TokenManager::new("first-secret-key!");
        let manager2 = TokenManager::new("other-secret-key!");
        let token = manager1
            .signing_key()
            .create_token()
            .expect("should create token");

        // Token created with secret1 should not verify with secret2
        assert!(!manager2.verify_token(&token));
    }

    #[test]
    fn test_rotate_ends_tokens_of_all_clones() {
        let manager = TokenManager::new("test-secret-key!");
        let clone = manager.clone();
        let token = manager
            .signing_key()
            .create_token()
            .expect("should create token");

        clone.rotate();

        assert!(!manager.verify_token(&token));
        assert!(!clone.verify_token(&token));
        let new_token = manager
            .signing_key()
            .create_token()
            .expect("should create token");
        assert!(clone.verify_token(&new_token));
    }

    #[test]
    fn test_token_of_old_signing_key_is_invalid_after_rotate() {
        let manager = TokenManager::new("test-secret-key!");
        let old_key = manager.signing_key();

        manager.rotate();

        let token = old_key.create_token().expect("should create token");
        assert!(!manager.verify_token(&token));
    }
}
