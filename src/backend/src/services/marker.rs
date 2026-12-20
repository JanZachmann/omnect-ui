//! Marker files for state that lasts one boot.
//!
//! A marker records whether an event has occurred or has been acknowledged.
//! The container's `/tmp/` survives a device reboot, so each marker stores the
//! boot id and a marker from an earlier boot counts as not set.

use anyhow::{Result, anyhow};
use log::{error, info};
use std::{
    fs, io,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// The host kernel's boot id; it changes on every boot.
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// A marker file that is valid only in the boot that set it.
pub struct MarkerFile {
    name: &'static str,
    label: &'static str,
}

impl MarkerFile {
    #[must_use]
    pub const fn new(name: &'static str, label: &'static str) -> Self {
        Self { name, label }
    }

    #[must_use]
    pub fn exists(&self) -> bool {
        match read_boot_id(Path::new(BOOT_ID_PATH)) {
            Ok(boot_id) => self.exists_in(&marker_dir(), &boot_id),
            Err(e) => {
                error!("Failed to read boot id for {} marker: {e}", self.label);
                false
            }
        }
    }

    /// Set the marker file for the current boot.
    pub fn set(&self) -> Result<()> {
        let boot_id = read_boot_id(Path::new(BOOT_ID_PATH))
            .map_err(|e| anyhow!("failed to set {} marker: {e}", self.label))?;
        self.set_in(&marker_dir(), &boot_id)
    }

    /// Set the marker file, logging errors instead of propagating them.
    pub fn set_or_log(&self) {
        if let Err(e) = self.set() {
            error!("{e}");
        }
    }

    /// Clear the marker file. A missing marker counts as cleared.
    pub fn clear(&self) -> Result<()> {
        self.clear_in(&marker_dir())
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> PathBuf {
        marker_dir().join(self.name)
    }

    fn exists_in(&self, dir: &Path, boot_id: &str) -> bool {
        match fs::read_to_string(dir.join(self.name)) {
            Ok(content) => content.trim() == boot_id,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => {
                error!("Failed to read {} marker: {e}", self.label);
                false
            }
        }
    }

    // The error text is the HTTP response body, so it carries the io error itself
    fn set_in(&self, dir: &Path, boot_id: &str) -> Result<()> {
        let path = dir.join(self.name);
        info!("Setting {} marker at: {}", self.label, path.display());
        fs::write(path, boot_id).map_err(|e| anyhow!("failed to set {} marker: {e}", self.label))
    }

    fn clear_in(&self, dir: &Path) -> Result<()> {
        match fs::remove_file(dir.join(self.name)) {
            Ok(()) => info!("Cleared {} marker", self.label),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow!("failed to clear {} marker: {e}", self.label)),
        }
        Ok(())
    }
}

fn read_boot_id(path: &Path) -> io::Result<String> {
    let boot_id = fs::read_to_string(path)?.trim().to_string();
    if boot_id.is_empty() {
        return Err(io::Error::new(ErrorKind::InvalidData, "empty boot id"));
    }
    Ok(boot_id)
}

#[cfg(not(any(test, feature = "mock")))]
fn marker_dir() -> PathBuf {
    PathBuf::from("/tmp/")
}

#[cfg(any(test, feature = "mock"))]
fn marker_dir() -> PathBuf {
    // Own directory: tests clear all files in the data directory
    let dir = std::env::temp_dir().join("omnect-ui-test").join("marker");
    std::fs::create_dir_all(&dir).expect("failed to create marker dir");
    dir
}

/// Set when automatic network rollback happens, cleared when user acknowledges.
pub static NETWORK_ROLLBACK_OCCURRED: MarkerFile =
    MarkerFile::new("network_rollback_occurred", "network rollback occurred");

/// Set when user dismisses the factory reset result modal.
pub static FACTORY_RESET_RESULT_ACKED: MarkerFile =
    MarkerFile::new("factory_reset_result_acked", "factory reset result acked");

/// Set when user dismisses the update validation modal.
pub static UPDATE_VALIDATION_ACKED: MarkerFile =
    MarkerFile::new("update_validation_acked", "update validation acked");

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: MarkerFile = MarkerFile::new("test_marker", "test");

    #[test]
    fn marker_set_in_this_boot_exists() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");

        MARKER
            .set_in(dir.path(), "boot-1")
            .expect("failed to set marker");

        assert!(MARKER.exists_in(dir.path(), "boot-1"));
    }

    #[test]
    fn marker_from_earlier_boot_does_not_exist() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");

        MARKER
            .set_in(dir.path(), "boot-1")
            .expect("failed to set marker");

        assert!(!MARKER.exists_in(dir.path(), "boot-2"));
    }

    #[test]
    fn marker_without_boot_id_does_not_exist() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");

        fs::write(dir.path().join(MARKER.name), "").expect("failed to write marker");

        assert!(!MARKER.exists_in(dir.path(), "boot-1"));
    }

    #[test]
    fn missing_marker_does_not_exist() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");

        assert!(!MARKER.exists_in(dir.path(), "boot-1"));
    }

    #[test]
    fn cleared_marker_does_not_exist() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        MARKER
            .set_in(dir.path(), "boot-1")
            .expect("failed to set marker");

        MARKER.clear_in(dir.path()).expect("failed to clear marker");

        assert!(!MARKER.exists_in(dir.path(), "boot-1"));
    }

    #[test]
    fn clearing_missing_marker_is_ok() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");

        assert!(MARKER.clear_in(dir.path()).is_ok());
    }

    #[test]
    fn clear_error_is_returned() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let file = dir.path().join("file");
        fs::write(&file, "").expect("failed to write file");

        let err = MARKER.clear_in(&file).expect_err("clear must fail");

        assert!(err.to_string().starts_with("failed to clear test marker: "));
    }

    #[test]
    fn set_error_is_returned() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let file = dir.path().join("file");
        fs::write(&file, "").expect("failed to write file");

        let err = MARKER.set_in(&file, "boot-1").expect_err("set must fail");

        assert!(err.to_string().starts_with("failed to set test marker: "));
    }

    #[test]
    fn boot_id_is_trimmed() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let path = dir.path().join("boot_id");
        fs::write(&path, "boot-1\n").expect("failed to write boot id");

        assert_eq!(
            read_boot_id(&path).expect("failed to read boot id"),
            "boot-1"
        );
    }

    #[test]
    fn empty_boot_id_is_an_error() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let path = dir.path().join("boot_id");
        fs::write(&path, "\n").expect("failed to write boot id");

        assert!(read_boot_id(&path).is_err());
    }
}
