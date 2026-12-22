//! Password management service
//!
//! Handles password hashing, storage, and validation independent of HTTP concerns.

use crate::config::AppConfig;
use anyhow::{Context, Result, anyhow, ensure};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use log::{debug, error};
use std::{
    fmt,
    fs::File,
    io::Write,
    path::Path,
    sync::{Mutex, PoisonError},
};

#[cfg(any(test, feature = "mock"))]
use std::sync::{LazyLock, MutexGuard};

#[cfg(any(test, feature = "mock"))]
#[allow(dead_code)]
static PASSWORD_FILE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

const MAX_RETRIES: u32 = 3;
const RETRY_DELAY_MS: u64 = 100;

// Serializes stores, so a restore cannot write an old snapshot over another store
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// A store failed and the previous password file could not be put back, so the
/// new password may be in effect
#[derive(Debug)]
pub struct RestoreFailed(pub anyhow::Error);

impl fmt::Display for RestoreFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed to restore the previous password file: {:#}",
            self.0
        )
    }
}

impl std::error::Error for RestoreFailed {}

/// Service for password management operations
pub struct PasswordService;

impl PasswordService {
    /// Acquire a lock for password file operations (test-only)
    ///
    /// This ensures that tests modifying the password file don't interfere with each other
    #[cfg(any(test, feature = "mock"))]
    #[allow(dead_code)]
    pub fn lock_for_test() -> MutexGuard<'static, ()> {
        PASSWORD_FILE_LOCK.lock().unwrap()
    }

    /// Validate a password against the stored hash
    ///
    /// # Arguments
    /// * `password` - The plaintext password to validate
    ///
    /// # Returns
    /// Result indicating success or failure
    pub fn validate_password(password: &str) -> Result<()> {
        debug!("validate_password() called");
        ensure!(!password.is_empty(), "failed to validate password: empty");

        let password_file = &AppConfig::get().paths.password_file;
        let password_hash =
            std::fs::read_to_string(password_file).context("failed to read password file")?;

        ensure!(
            !password_hash.is_empty(),
            "failed to validate password: hash is empty"
        );

        let parsed_hash = PasswordHash::new(&password_hash)
            .map_err(|e| anyhow!(e))
            .context("failed to parse password hash")?;

        Argon2::default()
            .verify_password(password.as_bytes(), &parsed_hash)
            .map_err(|e| anyhow!(e))
            .context("failed to verify password")
    }

    /// Hash a password using Argon2
    fn hash_password(password: &str) -> Result<String> {
        debug!("hash_password() called");

        Argon2::default()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
            .map_err(|e| anyhow!(e))
            .context("failed to hash password")
    }

    /// Writes to a `.tmp` file first, then renames to replace the target atomically.
    fn write_atomic(password_file: &Path, content: &[u8]) -> Result<()> {
        let temp_path = password_file.with_extension("tmp");
        let mut file = File::create(&temp_path).context("failed to create temp password file")?;
        file.write_all(content)
            .context("failed to write password file")?;
        file.sync_all().context("failed to sync password file")?;
        std::fs::rename(&temp_path, password_file).context("failed to replace password file")
    }

    /// Atomically write a password hash to file and verify it can be read back.
    fn write_password_hash_atomic(password_file: &Path, hash: &str, password: &str) -> Result<()> {
        Self::write_atomic(password_file, hash.as_bytes())?;
        Self::validate_password(password).context("failed to verify stored password")
    }

    /// Put back the password file as it was before a failed store
    fn restore(password_file: &Path, previous: Option<&[u8]>) -> Result<()> {
        let unchanged = match (std::fs::read(password_file), previous) {
            (Ok(content), Some(previous)) => content == previous,
            (Err(e), None) => e.kind() == std::io::ErrorKind::NotFound,
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        match previous {
            Some(content) => Self::write_atomic(password_file, content),
            None => match std::fs::remove_file(password_file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(e).context("failed to remove password file")
                }
                _ => Ok(()),
            },
        }
    }

    /// Store or update a password
    ///
    /// # Arguments
    /// * `password` - The plaintext password to store
    ///
    /// # Returns
    /// Result indicating success or failure. On an error the previous password
    /// file is put back, so the previous password stays in effect. Only if that
    /// also fails, the error contains [`RestoreFailed`].
    pub fn store_or_update_password(password: &str) -> Result<()> {
        debug!("store_or_update_password() called");

        let _guard = STORE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);

        let password_file = &AppConfig::get().paths.password_file;
        let previous = match std::fs::read(password_file) {
            Ok(content) => Some(content),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).context("failed to read current password file"),
        };
        let hash = Self::hash_password(password)?;
        let mut last_error = anyhow!("Unknown error");

        for i in 0..MAX_RETRIES {
            match Self::write_password_hash_atomic(password_file, &hash, password) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    log::warn!("store_or_update_password attempt {} failed: {:#}", i + 1, e);
                    last_error = e;
                    std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAY_MS));
                }
            }
        }

        if let Err(e) = Self::restore(password_file, previous.as_deref()) {
            let e = RestoreFailed(e);
            error!("{e}");
            return Err(anyhow!(e)).context(format!(
                "store_or_update_password failed after retries: {last_error:#}"
            ));
        }
        Err(last_error).context("store_or_update_password failed after retries")
    }

    /// Check if a password has been set
    ///
    /// # Returns
    /// true if password file exists, false otherwise
    #[must_use]
    pub fn password_exists() -> bool {
        AppConfig::get()
            .paths
            .password_file
            .try_exists()
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_password() {
        let hash = PasswordService::hash_password("testpassword").expect("should hash");
        assert_ne!(hash, "");
        assert!(hash.starts_with("$argon2"));
    }

    #[test]
    fn test_store_and_check_password() {
        let _lock = PasswordService::lock_for_test();

        // Clean up any existing password file first
        let password_file = &AppConfig::get().paths.password_file;
        let _ = std::fs::remove_file(password_file);

        assert!(!PasswordService::password_exists());

        PasswordService::store_or_update_password("testpass").expect("should store password");

        assert!(PasswordService::password_exists());

        // Cleanup
        let _ = std::fs::remove_file(password_file);
    }

    #[test]
    fn test_validate_password_from_previous_release() {
        // Created by argon2 0.5; devices keep their stored hash across updates.
        const STORED_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$HGHw67HpI+1WXkPHY9FtmQ$mfMwQkgUHtotw5oCvxSYGXxcVl2bm+gJ0uUmrRVQKfs";

        let _lock = PasswordService::lock_for_test();
        let password_file = &AppConfig::get().paths.password_file;
        std::fs::write(password_file, STORED_HASH).expect("should write password file");

        assert!(PasswordService::validate_password("legacy-password").is_ok());
        assert!(PasswordService::validate_password("wrong-password").is_err());

        let _ = std::fs::remove_file(password_file);
    }

    // An empty password is written but fails the read-back check
    #[test]
    fn test_failed_store_keeps_previous_password() {
        let _lock = PasswordService::lock_for_test();
        PasswordService::store_or_update_password("old-password").expect("should store password");

        assert!(PasswordService::store_or_update_password("").is_err());

        assert!(PasswordService::validate_password("old-password").is_ok());
    }

    #[test]
    fn test_failed_first_store_leaves_no_password_file() {
        let _lock = PasswordService::lock_for_test();
        let password_file = &AppConfig::get().paths.password_file;
        let _ = std::fs::remove_file(password_file);

        assert!(PasswordService::store_or_update_password("").is_err());

        assert!(!PasswordService::password_exists());
    }
}
