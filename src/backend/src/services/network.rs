use crate::{
    omnect_device_service_client::DeviceServiceClient,
    services::{marker, settings::SettingsService},
};
use anyhow::{Context, Result};
use ini::{EscapePolicy, Ini, ParseOption, Properties, SectionEntry, WriteOption};
use log::{error, info, warn};
pub use omnect_ui_core::types::{NetworkConfigRequest, SetNetworkConfigResponse};
use serde::{Deserialize, Serialize};
use serde_valid::Validate;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};
use tokio::{sync::broadcast, time::sleep};

// ============================================================================
// Macros
// ============================================================================

macro_rules! network_path {
    ($filename:expr) => {
        network_dir().join($filename)
    };
}

macro_rules! network_config_file {
    ($name:expr) => {
        network_path!(format!("10-{}.network", $name))
    };
}

macro_rules! network_backup_file {
    ($name:expr) => {
        network_path!(format!("10-{}.network.old", $name))
    };
}

// Marks that the interface had no config file of its own before the change
macro_rules! network_no_config_marker {
    ($name:expr) => {
        network_path!(format!("10-{}.network.none", $name))
    };
}

macro_rules! network_rollback_file {
    () => {
        rollback_dir().join("network_rollback.json")
    };
}

macro_rules! clear_rollback {
    () => {
        let _ = fs::remove_file(network_rollback_file!());
    };
}

// ============================================================================
// Static State
// ============================================================================

static SERVER_RESTART_TX: std::sync::OnceLock<broadcast::Sender<()>> = std::sync::OnceLock::new();

// State of the rollback record with this deadline. The wall clock can jump, so a login decides
// by this state, not by the clock.
static ROLLBACK_STATE: Mutex<Option<RollbackState>> = Mutex::new(None);

// Held during a network change: a second change would replace the backup of the first one.
// Async, because it is held across the requests to omnect-device-service.
static NETWORK_CHANGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ============================================================================
// Constants
// ============================================================================

// A failed reload during a rollback is retried, with the delay doubled after each failure
const RELOAD_ATTEMPTS: usize = 8;
const RELOAD_RETRY_DELAY: Duration = Duration::from_secs(1);
const RELOAD_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);

// ============================================================================
// Helpers
// ============================================================================

#[cfg(not(any(test, feature = "mock")))]
fn network_dir() -> PathBuf {
    PathBuf::from("/network/")
}

#[cfg(any(test, feature = "mock"))]
fn network_dir() -> PathBuf {
    std::env::temp_dir().join("omnect-ui-test").join("network")
}

#[cfg(not(any(test, feature = "mock")))]
fn rollback_dir() -> PathBuf {
    PathBuf::from("/tmp/")
}

#[cfg(any(test, feature = "mock"))]
fn rollback_dir() -> PathBuf {
    // Own directory: tests clear all files in the data directory
    let dir = std::env::temp_dir().join("omnect-ui-test").join("rollback");
    std::fs::create_dir_all(&dir).expect("failed to create rollback dir");
    dir
}

/// Container path of a network file that systemd-networkd uses on the host
///
/// Only the host directories that are mounted into the container can be read.
fn container_network_file(host_file: &Path) -> Option<PathBuf> {
    let file_name = host_file.file_name()?;
    let dir = match host_file.parent()?.to_str()? {
        "/etc/systemd/network" => network_dir(),
        "/usr/lib/systemd/network" => crate::config::AppConfig::get()
            .paths
            .system_network_dir
            .clone(),
        _ => return None,
    };
    Some(dir.join(file_name))
}

fn rollback_timeout_secs() -> u64 {
    SettingsService::get().network_rollback_timeout_secs.into()
}

// ============================================================================
// Structs
// ============================================================================

#[derive(Deserialize, Serialize, Clone, Debug)]
struct Rollback {
    network_config: NetworkConfigRequest,
    deadline: SystemTime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RollbackState {
    Waiting(SystemTime),
    Started(SystemTime),
}

/// A network change was refused, because the rollback of an earlier change is pending
#[derive(Debug, PartialEq, Eq)]
pub enum PendingRollback {
    Waiting,
    Started,
}

impl std::fmt::Display for PendingRollback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Waiting => write!(
                f,
                "An earlier network change waits for confirmation. Log in at its new address, or wait until it is rolled back."
            ),
            Self::Started => write!(
                f,
                "A network rollback is running. Try again when it is finished."
            ),
        }
    }
}

impl std::error::Error for PendingRollback {}

/// A network change was refused, because another one is running
#[derive(Debug, PartialEq, Eq)]
pub struct ChangeInProgress;

impl std::fmt::Display for ChangeInProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Another network change is running. Try again when it is finished."
        )
    }
}

impl std::error::Error for ChangeInProgress {}

// ============================================================================
// Service
// ============================================================================

/// Service for network configuration management operations
pub struct NetworkConfigService;

impl NetworkConfigService {
    /// Setup the server restart channel and return a receiver for restart signals
    ///
    /// # Returns
    /// Receiver for restart signals, or error if already initialized
    pub fn setup_restart_receiver() -> Result<broadcast::Receiver<()>, broadcast::Sender<()>> {
        let (tx, rx) = broadcast::channel(1);
        SERVER_RESTART_TX.set(tx).map(|()| rx)
    }

    /// Set network configuration with validation and rollback on error
    ///
    /// This is the main entry point for applying network configuration.
    /// It validates, applies, and handles rollback if needed.
    ///
    /// # Arguments
    /// * `service_client` - Device service client for network reload
    /// * `request` - Network configuration request with optional rollback settings
    ///
    /// # Returns
    /// Result with the network config response including rollback timeout, or an error
    #[allow(clippy::future_not_send)]
    pub async fn set_network_config<T>(
        service_client: &T,
        request: &NetworkConfigRequest,
    ) -> Result<SetNetworkConfigResponse>
    where
        T: DeviceServiceClient,
    {
        info!("set network config: {request:?}");

        request.validate().context("network validation failed")?;

        anyhow::ensure!(
            Path::new(&request.name)
                .file_name()
                .is_some_and(|f| f == request.name.as_str()),
            "invalid network interface name: must not contain path separators"
        );

        let enable_rollback = request.enable_rollback.unwrap_or(false);
        let switching_to_dhcp = request.switching_to_dhcp;

        Self::apply_network_config(service_client, request, enable_rollback, switching_to_dhcp)
            .await?;

        Ok(SetNetworkConfigResponse {
            rollback_timeout_seconds: rollback_timeout_secs(),
            ui_port: crate::config::AppConfig::get().ui.port,
            rollback_enabled: enable_rollback
                && request.is_server_addr
                && (request.ip_changed || switching_to_dhcp),
        })
    }

    /// Process any pending network configuration rollback
    ///
    /// Waits until the deadline, then restores the previous config and reloads it. The rollback
    /// record is kept until the reload succeeds, so that a restart of the process rolls back
    /// again.
    ///
    /// # Arguments
    /// * `service_client` - Device service client for rollback operations
    ///
    /// # Returns
    /// Result indicating success or failure; an error leaves the rollback unfinished
    pub async fn process_pending_rollback<T>(service_client: T) -> Result<()>
    where
        T: DeviceServiceClient + Clone + Send + Sync + 'static,
    {
        let rollback = loop {
            let remaining_time = {
                let mut state = Self::rollback_state();
                let rollback = match Self::read_rollback() {
                    Ok(Some(rollback)) => rollback,
                    Ok(None) => {
                        info!("no rollback found");
                        return Ok(());
                    }
                    Err(e) if Self::is_parse_error(&e) => {
                        // Without the record there is nothing to roll back to
                        error!("remove unreadable rollback: {e:#}");
                        clear_rollback!();
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                };

                if let Ok(remaining_time) = rollback.deadline.duration_since(SystemTime::now()) {
                    info!("pending rollback found: {rollback:?}");
                    *state = Some(RollbackState::Waiting(rollback.deadline));
                    remaining_time
                } else {
                    *state = Some(RollbackState::Started(rollback.deadline));
                    drop(state);
                    break rollback;
                }
            };

            info!(
                "await cancel rollback within: {}s",
                remaining_time.as_secs()
            );
            sleep(remaining_time).await;
        };

        info!("rollback: {rollback:?}");
        Self::rollback_network_config(&rollback.network_config.name)?;
        Self::reload_network_with_retry(&service_client).await?;

        // The network config is restored, so failures from here on must not end the process
        marker::NETWORK_ROLLBACK_OCCURRED.set_or_log();
        if let Err(e) = Self::trigger_server_restart() {
            error!("{e:#}");
        }

        let mut state = Self::rollback_state();
        clear_rollback!();
        *state = None;
        drop(state);
        Ok(())
    }

    /// Cancel a pending network configuration rollback
    ///
    /// A rollback that has started is not cancelled any more.
    pub fn cancel_rollback() {
        let state = Self::rollback_state();
        let rollback = match Self::read_rollback() {
            Ok(Some(rollback)) => rollback,
            Ok(None) => return,
            Err(e) => {
                error!("failed to cancel network rollback: {e:#}");
                return;
            }
        };

        if Self::rollback_started(*state, &rollback) {
            info!("network rollback has started and is not cancelled");
        } else {
            clear_rollback!();
            info!("pending network rollback cancelled");
        }
        // Held until here, so that the rollback cannot start between the check and the removal
        drop(state);
    }

    #[cfg(test)]
    fn rollback_exists() -> bool {
        network_rollback_file!().exists()
    }

    fn rollback_started(state: Option<RollbackState>, rollback: &Rollback) -> bool {
        match state {
            Some(RollbackState::Started(deadline)) if deadline == rollback.deadline => true,
            Some(RollbackState::Waiting(deadline)) if deadline == rollback.deadline => false,
            // The rollback task has not read this record yet, e.g. right after a start
            _ => SystemTime::now() >= rollback.deadline,
        }
    }

    /// Refuse a network change while a rollback record exists: a change replaces the backup
    /// that the rollback restores
    fn ensure_no_pending_rollback(state: Option<RollbackState>) -> Result<()> {
        match Self::read_rollback()? {
            Some(rollback) if Self::rollback_started(state, &rollback) => {
                Err(PendingRollback::Started.into())
            }
            Some(_) => Err(PendingRollback::Waiting.into()),
            None => Ok(()),
        }
    }

    fn rollback_state() -> MutexGuard<'static, Option<RollbackState>> {
        ROLLBACK_STATE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the rollback record, `None` if there is none
    fn read_rollback() -> Result<Option<Rollback>> {
        let path = network_rollback_file!();
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).context(format!("failed to open rollback file: {}", path.display()));
            }
        };
        serde_json::from_reader(file).map(Some).context(format!(
            "failed to deserialize rollback: {}",
            path.display()
        ))
    }

    /// Reload the network config, retry with a growing delay on failure
    #[allow(clippy::future_not_send)]
    async fn reload_network_with_retry<T>(service_client: &T) -> Result<()>
    where
        T: DeviceServiceClient,
    {
        let mut delay = RELOAD_RETRY_DELAY;
        for attempt in 1..RELOAD_ATTEMPTS {
            match service_client.reload_network().await {
                Ok(()) => return Ok(()),
                Err(e) => error!(
                    "failed to reload network ({attempt}/{RELOAD_ATTEMPTS}), retry in {}s: {e:#}",
                    delay.as_secs()
                ),
            }
            sleep(delay).await;
            delay = (delay * 2).min(RELOAD_RETRY_MAX_DELAY);
        }
        service_client.reload_network().await.context(format!(
            "failed to reload network ({RELOAD_ATTEMPTS}/{RELOAD_ATTEMPTS})"
        ))
    }

    fn is_parse_error(e: &anyhow::Error) -> bool {
        e.downcast_ref::<serde_json::Error>()
            .is_some_and(|e| !e.is_io())
    }

    /// Rollback network configuration to the previous backup
    ///
    /// If the interface had no config file of its own before, removing the written one brings
    /// back the config it used. Without backup and marker, the rollback is done already.
    ///
    /// # Arguments
    /// * `network_name` - Name of the network interface to rollback
    ///
    /// # Returns
    /// Result indicating success or failure
    fn rollback_network_config(network_name: &str) -> Result<()> {
        let config_file = network_config_file!(network_name);
        let backup_file = network_backup_file!(network_name);
        let no_config_marker = network_no_config_marker!(network_name);

        if !Self::rename_if_exists(&backup_file, &config_file)? && no_config_marker.exists() {
            Self::remove_if_exists(&config_file)?;
            Self::remove_if_exists(&no_config_marker)?;
        }
        Ok(())
    }

    /// Restore the previous network configuration and let systemd-networkd load it
    ///
    /// Errors are only logged, so that the caller can return the error that caused the restore.
    #[allow(clippy::future_not_send)]
    async fn restore_network_config<T>(service_client: &T, network_name: &str)
    where
        T: DeviceServiceClient,
    {
        info!("restore previous network config of {network_name}");

        if let Err(e) = Self::rollback_network_config(network_name) {
            error!("failed to restore network config: {e:#}");
            return;
        }

        // The failed reload may have loaded the new config already.
        if let Err(e) = service_client.reload_network().await {
            error!("failed to reload restored network config: {e:#}");
        }
    }

    /// Atomically copy a file if it exists
    ///
    /// # Arguments
    /// * `src` - Source file path
    /// * `dest` - Destination file path
    ///
    /// # Returns
    /// Result with bool indicating if copy happened (true) or source didn't exist (false)
    fn copy_if_exists(src: &Path, dest: &Path) -> Result<bool> {
        match fs::copy(src, dest) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).context(format!(
                "failed to copy {} to {}",
                src.display(),
                dest.display()
            )),
        }
    }

    /// Flush a file and its directory entry to disk
    fn sync_file(path: &Path) -> Result<()> {
        fs::File::open(path)
            .and_then(|file| file.sync_all())
            .context(format!("failed to sync {}", path.display()))?;
        Self::sync_dir(path.parent().context("failed to get parent directory")?)
    }

    fn sync_dir(dir: &Path) -> Result<()> {
        fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .context(format!("failed to sync {}", dir.display()))
    }

    /// Remove a file if it exists
    fn remove_if_exists(path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).context(format!("failed to remove {}", path.display())),
        }
    }

    /// Atomically rename a file if it exists
    ///
    /// # Arguments
    /// * `src` - Source file path
    /// * `dest` - Destination file path
    ///
    /// # Returns
    /// Result with bool indicating if rename happened (true) or source didn't exist (false)
    fn rename_if_exists(src: &Path, dest: &Path) -> Result<bool> {
        match fs::rename(src, dest) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).context(format!(
                "failed to rename {} to {}",
                src.display(),
                dest.display()
            )),
        }
    }

    /// Trigger a server restart by sending signal through the restart channel
    ///
    /// # Returns
    /// Result indicating success or failure
    ///
    /// # Errors
    /// Returns error if the restart channel has not been initialized or if sending fails
    fn trigger_server_restart() -> Result<()> {
        let tx = SERVER_RESTART_TX
            .get()
            .context("failed to trigger restart: channel not initialized")?
            .clone();

        // Spawn a task to delay the restart signal so the HTTP response has time to be sent to the client
        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            if let Err(e) = tx.send(()) {
                error!("failed to send restart signal after delay: {e}");
            }
        });

        Ok(())
    }

    /// Apply network configuration to systemd-networkd
    ///
    /// # Arguments
    /// * `service_client` - Device service client for network reload
    /// * `network` - Network configuration to apply
    /// * `enable_rollback` - Whether to enable automatic rollback for IP changes
    ///
    /// # Returns
    /// Result indicating success or failure
    #[allow(clippy::future_not_send)]
    async fn apply_network_config<T>(
        service_client: &T,
        network: &NetworkConfigRequest,
        enable_rollback: bool,
        switching_to_dhcp: bool,
    ) -> Result<()>
    where
        T: DeviceServiceClient,
    {
        info!("apply network config");

        let Ok(_change) = NETWORK_CHANGE.try_lock() else {
            return Err(ChangeInProgress.into());
        };
        Self::ensure_no_pending_rollback(*Self::rollback_state())?;
        let base_file = Self::backup_current_network_config(service_client, &network.name).await?;

        let server_addr_changes =
            network.is_server_addr && (network.ip_changed || switching_to_dhcp);
        // Only create rollback if user explicitly requested it
        let with_rollback = enable_rollback && server_addr_changes;

        if let Err(e) = Self::activate_network_config(
            service_client,
            network,
            base_file.as_deref(),
            with_rollback,
            server_addr_changes,
        )
        .await
        {
            // The files belong to the pending rollback
            if e.is::<PendingRollback>() {
                return Err(e);
            }
            Self::restore_network_config(service_client, &network.name).await;
            if with_rollback {
                clear_rollback!();
            }
            return Err(e);
        }

        Ok(())
    }

    /// Write the network configuration and let systemd-networkd load it
    ///
    /// The rollback record is written first, so that a crash after the config is written
    /// still rolls back at the next start.
    #[allow(clippy::future_not_send)]
    async fn activate_network_config<T>(
        service_client: &T,
        network: &NetworkConfigRequest,
        base_file: Option<&Path>,
        with_rollback: bool,
        restart_server: bool,
    ) -> Result<()>
    where
        T: DeviceServiceClient,
    {
        if with_rollback {
            Self::create_rollback(network)?;
        }

        Self::write_network_config(network, base_file)?;
        service_client.reload_network().await?;

        // Always restart server when server IP changes (regardless of rollback)
        if restart_server {
            Self::trigger_server_restart()?;
        }

        Ok(())
    }

    /// Backup the config file of the interface
    ///
    /// Without a config file of its own, the interface must be known to omnect-device-service,
    /// and a marker tells the rollback to remove the written file.
    ///
    /// # Returns
    /// The config file that the new config is based on: the interface's own file, else the
    /// file that systemd-networkd uses for it, if the container can read it
    #[allow(clippy::future_not_send)]
    async fn backup_current_network_config<T>(
        service_client: &T,
        network_name: &str,
    ) -> Result<Option<PathBuf>>
    where
        T: DeviceServiceClient,
    {
        info!("backup {network_name}");

        let config_file = network_config_file!(network_name);
        let backup_file = network_backup_file!(network_name);
        let no_config_marker = network_no_config_marker!(network_name);

        // left from an earlier change
        Self::remove_if_exists(&backup_file)?;
        Self::remove_if_exists(&no_config_marker)?;

        let base_file = if Self::copy_if_exists(&config_file, &backup_file)? {
            Some(config_file)
        } else {
            // `[Match] Name=` takes globs, so a name that is not an interface, e.g. `*`, could
            // match every interface.
            let status = service_client
                .status()
                .await
                .context("failed to get device status")?;
            let iface = status
                .network_status
                .network_interfaces
                .iter()
                .find(|iface| iface.name == network_name)
                .context(format!("failed to find network interface {network_name}"))?;

            info!("no backup: {network_name} has no config file of its own");
            fs::write(&no_config_marker, "")
                .context(format!("failed to write {}", no_config_marker.display()))?;

            let base_file = container_network_file(&iface.file);
            if base_file.is_none() {
                warn!(
                    "cannot read {} of {network_name}: its options are not kept",
                    iface.file.display()
                );
            }
            base_file
        };

        // A rollback after a power loss restores from the backup or the marker
        if no_config_marker.exists() {
            Self::sync_file(&no_config_marker)?;
        } else {
            Self::sync_file(&backup_file)?;
        }
        Ok(base_file)
    }

    /// Write network configuration to systemd-networkd file
    ///
    /// The config keeps the options of `base_file`. If it cannot be read, the config has only
    /// the options that the UI sets.
    fn write_network_config(
        network: &NetworkConfigRequest,
        base_file: Option<&Path>,
    ) -> Result<()> {
        let base = base_file.and_then(Self::read_network_file);
        let ini = Self::build_network_config(base.as_ref(), network)?;
        let config_path = network_config_file!(&network.name);

        info!("write network config to {}: {ini:?}", config_path.display());

        // The values are written as read; `build_network_config` rejects control characters
        let opt = WriteOption {
            escape_policy: EscapePolicy::Nothing,
            ..WriteOption::default()
        };
        ini.write_to_file_opt(&config_path, opt).context(format!(
            "failed to write network config: {}",
            config_path.display()
        ))?;

        Ok(())
    }

    fn read_network_file(path: &Path) -> Option<Ini> {
        fs::read_to_string(path)
            .map_err(anyhow::Error::from)
            .and_then(|text| Self::parse_network_file(&text))
            .inspect_err(|e| {
                warn!(
                    "failed to read {}: its options are not kept: {e:#}",
                    path.display()
                );
            })
            .ok()
    }

    fn parse_network_file(text: &str) -> Result<Ini> {
        // systemd-networkd ignores leading white space, so an indented `#` starts a comment. The
        // written config has no comments.
        let lines: Vec<&str> = text
            .strip_prefix('\u{feff}')
            .unwrap_or(text)
            .lines()
            .map(str::trim_start)
            .filter(|line| !line.starts_with(['#', ';']))
            .collect();
        // rust-ini joins continued lines in another way than systemd-networkd
        anyhow::ensure!(
            !lines.iter().any(|line| line.trim_end().ends_with('\\')),
            "continued lines are not supported"
        );
        let text: String = lines.iter().flat_map(|line| [*line, "\n"]).collect();
        // Values stay as written: systemd-networkd parses quotes and escapes itself
        let opt = ParseOption {
            enabled_quote: false,
            enabled_escape: false,
            ..ParseOption::default()
        };
        let ini = Ini::load_from_str_opt(&text, opt)?;
        // A broken line becomes part of the next key or of the section name
        let names = ini.iter().flat_map(|(section, props)| {
            section.into_iter().chain(props.iter().map(|(key, _)| key))
        });
        for name in names {
            anyhow::ensure!(
                !name.chars().any(char::is_control),
                "invalid line: {name:?}"
            );
        }
        Ok(ini)
    }

    /// Build the config of the interface from the options of `base`
    ///
    /// `[Match]` selects only the interface, and the UI's values replace the `[Network]` keys
    /// that the UI sets. `[Address]` sections and default routes of `base` would add to the
    /// address and gateway of the UI, so they are left out. With DHCP, the keys that turn off the
    /// DNS servers and gateway of DHCP are left out. All other keys and sections stay.
    fn build_network_config(base: Option<&Ini>, network: &NetworkConfigRequest) -> Result<Ini> {
        const UI_KEYS: [&str; 4] = ["DHCP", "Address", "Gateway", "DNS"];
        const DHCP_SECTIONS: [&str; 4] = ["DHCP", "DHCPv4", "DHCPv6", "IPv6AcceptRA"];
        const DHCP_KEYS: [&str; 2] = ["UseDNS", "UseGateway"];

        let mut ini = Ini::new();
        ini.with_section(Some("Match"))
            .set("Name", Self::ensure_single_line(&network.name)?);

        // Keys before the first section are not valid, so the general section is left out
        for (name, props) in base.into_iter().flat_map(Ini::iter) {
            let Some(name) = name.filter(|name| *name != "Match" && *name != "Address") else {
                continue;
            };
            if name == "Route" && Self::is_default_route(props) {
                continue;
            }
            let props = if network.dhcp && DHCP_SECTIONS.contains(&name) {
                // `UseGateway=yes` stays: without it, `UseRoutes=no` would turn off the gateway
                let mut kept = Properties::default();
                for (key, value) in props
                    .iter()
                    .filter(|(key, value)| !(DHCP_KEYS.contains(key) && Self::is_false(value)))
                {
                    kept.append(key, value);
                }
                if kept.is_empty() {
                    continue;
                }
                kept
            } else {
                props.clone()
            };
            // A section can occur more than once, e.g. `[Route]`
            match ini.entry(Some(name.to_owned())) {
                SectionEntry::Vacant(entry) => {
                    entry.insert(props);
                }
                SectionEntry::Occupied(mut entry) => entry.append(props),
            }
        }

        for props in ini.section_all_mut(Some("Network")) {
            for key in UI_KEYS {
                props.remove_all(key).for_each(drop);
            }
        }

        let network_section = ini
            .entry(Some("Network".to_owned()))
            .or_insert_with(Properties::default);

        if network.dhcp {
            network_section.append("DHCP", "yes");
        } else {
            let ip = network.ip.as_ref().context("network ip missing")?;
            let mask = network.netmask.context("network mask missing")?;

            network_section.append(
                "Address",
                format!("{}/{mask}", Self::ensure_single_line(ip)?),
            );

            for gateway in &network.gateway {
                network_section.append("Gateway", Self::ensure_single_line(gateway)?);
            }

            for dns in &network.dns {
                network_section.append("DNS", Self::ensure_single_line(dns)?);
            }
        }

        Ok(ini)
    }

    /// A route with a gateway and without a destination, or with a destination of prefix
    /// length 0, is a default route
    fn is_default_route(route: &Properties) -> bool {
        // The last `Destination=` counts
        route.contains_key("Gateway")
            && route
                .get_all("Destination")
                .next_back()
                .map(str::trim)
                .is_none_or(|dest| {
                    dest.is_empty()
                        || dest
                            .split_once('/')
                            .is_some_and(|(_, len)| len.parse::<u8>() == Ok(0))
                })
    }

    /// The false values of a systemd boolean
    fn is_false(value: &str) -> bool {
        ["0", "no", "n", "false", "f", "off"]
            .iter()
            .any(|false_value| value.trim().eq_ignore_ascii_case(false_value))
    }

    /// A control character, e.g. a line break, would add keys to the config, and a backslash
    /// at the end would join the next line to the value
    fn ensure_single_line(value: &str) -> Result<&str> {
        anyhow::ensure!(
            !value.chars().any(|c| c.is_control() || c == '\\'),
            "invalid network config value: {value:?}"
        );
        Ok(value)
    }

    /// Create a rollback entry for network configuration changes
    ///
    /// # Arguments
    /// * `network` - Network configuration to create rollback for
    ///
    /// # Returns
    /// Result indicating success or failure
    fn create_rollback(network: &NetworkConfigRequest) -> Result<()> {
        let rollback = Rollback {
            network_config: network.clone(),
            deadline: SystemTime::now() + Duration::from_secs(rollback_timeout_secs()),
        };

        info!("create rollback: {rollback:?}");

        let mut state = Self::rollback_state();
        Self::ensure_no_pending_rollback(*state)?;
        Self::write_rollback(&rollback)?;
        *state = Some(RollbackState::Waiting(rollback.deadline));
        drop(state);
        Ok(())
    }

    fn write_rollback(rollback: &Rollback) -> Result<()> {
        let path = network_rollback_file!();
        let temp_path = path.with_extension("tmp");

        // Replaced by rename, so that a crash leaves the old record or the new one, never a
        // partial one; synced, so that it is on disk before the config that it rolls back
        let file = fs::File::create(&temp_path).context(format!(
            "failed to create rollback file: {}",
            temp_path.display()
        ))?;
        serde_json::to_writer_pretty(&file, rollback)
            .context(format!("failed to serialize rollback: {}", path.display()))?;
        file.sync_all().context(format!(
            "failed to sync rollback file: {}",
            temp_path.display()
        ))?;
        fs::rename(&temp_path, &path).context(format!(
            "failed to replace rollback file: {}",
            path.display()
        ))?;
        Self::sync_dir(&rollback_dir())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // The tests share one rollback file and the rollback marker
    pub(crate) static ROLLBACK_FILE_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    fn create_valid_dhcp_config() -> NetworkConfigRequest {
        NetworkConfigRequest {
            is_server_addr: false,
            ip_changed: false,
            name: "eth0".to_string(),
            dhcp: true,
            previous_ip: Some("192.168.1.100".to_string()),
            ip: None,
            netmask: None,
            gateway: vec![],
            dns: vec![],
            enable_rollback: None,
            switching_to_dhcp: true,
        }
    }

    fn create_valid_static_config() -> NetworkConfigRequest {
        NetworkConfigRequest {
            is_server_addr: false,
            ip_changed: false,
            name: "eth0".to_string(),
            dhcp: false,
            previous_ip: Some("192.168.1.100".to_string()),
            ip: Some("192.168.1.101".to_string()),
            netmask: Some(24),
            gateway: vec!["192.168.1.1".to_string()],
            dns: vec!["8.8.8.8".to_string(), "8.8.4.4".to_string()],
            enable_rollback: None,
            switching_to_dhcp: false,
        }
    }

    mod validation {
        use super::*;

        #[test]
        fn valid_dhcp_config_passes() {
            let request = create_valid_dhcp_config();
            assert!(request.validate().is_ok());
        }

        #[test]
        fn valid_static_config_passes() {
            let request = create_valid_static_config();
            assert!(request.validate().is_ok());
        }

        #[test]
        fn empty_interface_name_fails() {
            let mut request = create_valid_dhcp_config();
            request.name = String::new();
            assert!(request.validate().is_err());
        }

        #[test]
        fn netmask_above_32_fails() {
            let mut request = create_valid_static_config();
            request.netmask = Some(33);
            assert!(request.validate().is_err());
        }

        #[test]
        fn netmask_at_boundary_passes() {
            let mut request = create_valid_static_config();
            request.netmask = Some(32);
            assert!(request.validate().is_ok());
        }

        #[test]
        fn netmask_zero_passes() {
            let mut request = create_valid_static_config();
            request.netmask = Some(0);
            assert!(request.validate().is_ok());
        }
    }

    mod ini_generation {
        use super::*;
        use tempfile::TempDir;

        const WLAN: &str = "[Match]\nType=wlan\nKernelCommandLine=!nfsroot\n\n[Network]\nDHCP=yes\n\n[DHCP]\nRouteMetric=10\nClientIdentifier=mac\n";

        fn request(name: &str, dhcp: bool) -> NetworkConfigRequest {
            let base = if dhcp {
                create_valid_dhcp_config()
            } else {
                create_valid_static_config()
            };
            NetworkConfigRequest {
                name: name.to_string(),
                ..base
            }
        }

        /// Writes the config of `network` based on `base` and returns the written file
        fn write(network: &NetworkConfigRequest, base: Option<&str>) -> String {
            let temp_dir = TempDir::new().expect("failed to create temp dir");
            let base_file = temp_dir.path().join("80-base.network");
            if let Some(base) = base {
                fs::write(&base_file, base).expect("failed to write base");
            }
            fs::create_dir_all(network_dir()).expect("failed to create network dir");

            NetworkConfigService::write_network_config(network, Some(&base_file))
                .expect("failed to write network config");

            let config_file = network_config_file!(&network.name);
            let contents = fs::read_to_string(&config_file).expect("failed to read config");
            fs::remove_file(&config_file).expect("failed to remove config");
            contents
        }

        #[test]
        fn dhcp_without_base() {
            assert_eq!(
                write(&request("ini0", true), None),
                "[Match]\nName=ini0\n\n[Network]\nDHCP=yes\n"
            );
        }

        #[test]
        fn static_without_base() {
            assert_eq!(
                write(&request("ini1", false), None),
                "[Match]\nName=ini1\n\n[Network]\nAddress=192.168.1.101/24\nGateway=192.168.1.1\nDNS=8.8.8.8\nDNS=8.8.4.4\n"
            );
        }

        #[test]
        fn dhcp_keeps_options_of_base() {
            assert_eq!(
                write(&request("ini2", true), Some(WLAN)),
                "[Match]\nName=ini2\n\n[Network]\nDHCP=yes\n\n[DHCP]\nRouteMetric=10\nClientIdentifier=mac\n"
            );
        }

        #[test]
        fn static_replaces_ui_keys_of_base() {
            let base = "[Match]\nName=ini3\n\n[Network]\nDHCP=yes\nDNS=1.1.1.1\nLinkLocalAddressing=no\nGateway=10.0.0.1\n\n[DHCP]\nRouteMetric=10\n";

            assert_eq!(
                write(&request("ini3", false), Some(base)),
                "[Match]\nName=ini3\n\n[Network]\nLinkLocalAddressing=no\nAddress=192.168.1.101/24\nGateway=192.168.1.1\nDNS=8.8.8.8\nDNS=8.8.4.4\n\n[DHCP]\nRouteMetric=10\n"
            );
        }

        #[test]
        fn keeps_repeated_sections_and_values_as_written() {
            let base = "# comment\n[Network]\nDHCP=yes\nDNS=1.1.1.1\n\n[Route]\nGateway=10.0.0.1\nDestination=10.1.0.0/16\n\n[Network]\nDNS=1.0.0.1\nDomains=\"a b\" c\\d\n\n[Route]\nGateway=10.0.0.3\nDestination=10.2.0.0/16\n";

            assert_eq!(
                write(&request("ini4", true), Some(base)),
                "[Match]\nName=ini4\n\n[Network]\nDHCP=yes\n\n[Route]\nGateway=10.0.0.1\nDestination=10.1.0.0/16\n\n[Network]\nDomains=\"a b\" c\\d\n\n[Route]\nGateway=10.0.0.3\nDestination=10.2.0.0/16\n"
            );
        }

        const ADDRESSES_AND_ROUTES: &str = "[Network]\nDHCP=yes\n\n[Address]\nAddress=10.0.0.5/24\n\n[Route]\nGateway=10.0.0.1\n\n[Route]\nGateway=10.0.0.1\nDestination=10.1.0.0/16\n\n[Address]\nAddress=10.0.0.6/24\n\n[Route]\nGateway=10.0.0.2\nMetric=10\n\n[Route]\nGateway=10.0.0.3\nDestination=0.0.0.0/0\n\n[Route]\nGateway=fe80::1\nDestination=0::/00\n\n[Route]\nDestination=10.1.0.0/16\nGateway=10.0.0.4\nDestination=0.0.0.0/0\n";

        #[test]
        fn static_drops_addresses_and_default_routes_of_base() {
            assert_eq!(
                write(&request("ini14", false), Some(ADDRESSES_AND_ROUTES)),
                "[Match]\nName=ini14\n\n[Network]\nAddress=192.168.1.101/24\nGateway=192.168.1.1\nDNS=8.8.8.8\nDNS=8.8.4.4\n\n[Route]\nGateway=10.0.0.1\nDestination=10.1.0.0/16\n"
            );
        }

        #[test]
        fn dhcp_drops_addresses_and_default_routes_of_base() {
            assert_eq!(
                write(&request("ini15", true), Some(ADDRESSES_AND_ROUTES)),
                "[Match]\nName=ini15\n\n[Network]\nDHCP=yes\n\n[Route]\nGateway=10.0.0.1\nDestination=10.1.0.0/16\n"
            );
        }

        const DHCP_OPTIONS: &str = "[Network]\nDHCP=no\n\n[DHCP]\nUseDNS=No\nRouteMetric=10\n\n[DHCPv4]\nUseDNS=false\nUseGateway=0\nUseNTP=no\n\n[DHCPv6]\nUseDNS=off\n\n[IPv6AcceptRA]\nUseDNS=no\nUseGateway=no\n\n[DHCPv4]\nUseRoutes=no\nUseGateway=yes\n";

        #[test]
        fn dhcp_drops_options_that_turn_off_dhcp_dns_and_gateway() {
            assert_eq!(
                write(&request("ini16", true), Some(DHCP_OPTIONS)),
                "[Match]\nName=ini16\n\n[Network]\nDHCP=yes\n\n[DHCP]\nRouteMetric=10\n\n[DHCPv4]\nUseNTP=no\n\n[DHCPv4]\nUseRoutes=no\nUseGateway=yes\n"
            );
        }

        #[test]
        fn static_keeps_dhcp_options_of_base() {
            assert_eq!(
                write(&request("ini17", false), Some(DHCP_OPTIONS)),
                "[Match]\nName=ini17\n\n[Network]\nAddress=192.168.1.101/24\nGateway=192.168.1.1\nDNS=8.8.8.8\nDNS=8.8.4.4\n\n[DHCP]\nUseDNS=No\nRouteMetric=10\n\n[DHCPv4]\nUseDNS=false\nUseGateway=0\nUseNTP=no\n\n[DHCPv6]\nUseDNS=off\n\n[IPv6AcceptRA]\nUseDNS=no\nUseGateway=no\n\n[DHCPv4]\nUseRoutes=no\nUseGateway=yes\n"
            );
        }

        #[test]
        fn base_without_network_section_gets_one() {
            assert_eq!(
                write(
                    &request("ini5", true),
                    Some("[Match]\nType=ether\n\n[Link]\nMTUBytes=1400\n")
                ),
                "[Match]\nName=ini5\n\n[Link]\nMTUBytes=1400\n\n[Network]\nDHCP=yes\n"
            );
        }

        #[test]
        fn unparsable_base_is_left_out() {
            assert_eq!(
                write(&request("ini6", true), Some("[Network\nDHCP=yes\n")),
                "[Match]\nName=ini6\n\n[Network]\nDHCP=yes\n"
            );
        }

        #[test]
        fn indented_comment_does_not_hide_ui_key() {
            assert_eq!(
                write(
                    &request("ini8", false),
                    Some("[Network]\n  # use DHCP\nDHCP=yes\n")
                ),
                "[Match]\nName=ini8\n\n[Network]\nAddress=192.168.1.101/24\nGateway=192.168.1.1\nDNS=8.8.8.8\nDNS=8.8.4.4\n"
            );
        }

        #[test]
        fn base_with_line_without_key_is_left_out() {
            assert_eq!(
                write(
                    &request("ini9", false),
                    Some("[Network]\nnote\nDHCP=yes\n\n[DHCP]\nRouteMetric=10\n")
                ),
                "[Match]\nName=ini9\n\n[Network]\nAddress=192.168.1.101/24\nGateway=192.168.1.1\nDNS=8.8.8.8\nDNS=8.8.4.4\n"
            );
        }

        #[test]
        fn base_with_byte_order_mark_is_read() {
            assert_eq!(
                write(&request("ini10", true), Some(&format!("\u{feff}{WLAN}"))),
                "[Match]\nName=ini10\n\n[Network]\nDHCP=yes\n\n[DHCP]\nRouteMetric=10\nClientIdentifier=mac\n"
            );
        }

        #[test]
        fn comment_that_ends_in_backslash_is_ignored() {
            assert_eq!(
                write(
                    &request("ini12", true),
                    Some(&format!("# see C:\\\n{WLAN}"))
                ),
                "[Match]\nName=ini12\n\n[Network]\nDHCP=yes\n\n[DHCP]\nRouteMetric=10\nClientIdentifier=mac\n"
            );
        }

        #[test]
        fn base_with_broken_section_header_is_left_out() {
            assert_eq!(
                write(
                    &request("ini13", true),
                    Some("[Network]\nDHCP=yes\n[DHCP\nRouteMetric=10\n[Route]\nGateway=1.2.3.4\n")
                ),
                "[Match]\nName=ini13\n\n[Network]\nDHCP=yes\n"
            );
        }

        #[test]
        fn base_with_continued_line_is_left_out() {
            for base in [
                "[Network]\nNTP=a \\\n  b\n\n[DHCP]\nRouteMetric=10\n",
                "[DHCP]\nRouteMetric=10\n\n[Network]\nDomains=example.com\\",
            ] {
                assert_eq!(
                    write(&request("ini11", true), Some(base)),
                    "[Match]\nName=ini11\n\n[Network]\nDHCP=yes\n",
                    "{base:?}"
                );
            }
        }

        #[test]
        fn rejects_line_break_or_backslash_in_value() {
            for dns in ["8.8.8.8\n[Network]", "8.8.8.8\\"] {
                let network = NetworkConfigRequest {
                    dns: vec![dns.to_string()],
                    ..request("ini7", false)
                };

                assert!(
                    NetworkConfigService::build_network_config(None, &network).is_err(),
                    "{dns:?}"
                );
            }
        }

        #[test]
        fn maps_mounted_host_dirs() {
            let system_dir = &crate::config::AppConfig::get().paths.system_network_dir;

            for (host_file, expected) in [
                (
                    "/usr/lib/systemd/network/80-wlan.network",
                    Some(system_dir.join("80-wlan.network")),
                ),
                ("/lib/systemd/network/80-wired.network", None),
                (
                    "/etc/systemd/network/20-eth0.network",
                    Some(network_dir().join("20-eth0.network")),
                ),
                ("/run/systemd/network/10-eth0.network", None),
                ("/usr/lib/systemd/network/sub/80-wlan.network", None),
                ("", None),
            ] {
                assert_eq!(
                    container_network_file(Path::new(host_file)),
                    expected,
                    "{host_file}"
                );
            }
        }
    }

    mod rollback_response {
        use super::*;

        #[test]
        fn response_includes_rollback_timeout() {
            let response = SetNetworkConfigResponse {
                rollback_timeout_seconds: u64::from(
                    omnect_ui_core::types::DEFAULT_NETWORK_ROLLBACK_TIMEOUT_SECS,
                ),
                ui_port: 1977,
                rollback_enabled: true,
            };

            assert_eq!(
                response.rollback_timeout_seconds,
                u64::from(omnect_ui_core::types::DEFAULT_NETWORK_ROLLBACK_TIMEOUT_SECS)
            );
        }

        #[test]
        fn rollback_enabled_when_ip_changed_and_is_server() {
            let response = SetNetworkConfigResponse {
                rollback_timeout_seconds:
                    omnect_ui_core::types::DEFAULT_NETWORK_ROLLBACK_TIMEOUT_SECS.into(),
                ui_port: 1977,
                rollback_enabled: true,
            };

            assert!(response.rollback_enabled);
        }

        #[test]
        fn rollback_disabled_when_not_requested() {
            let response = SetNetworkConfigResponse {
                rollback_timeout_seconds:
                    omnect_ui_core::types::DEFAULT_NETWORK_ROLLBACK_TIMEOUT_SECS.into(),
                ui_port: 1977,
                rollback_enabled: false,
            };

            assert!(!response.rollback_enabled);
        }
    }

    mod rollback_processing {
        use super::*;
        use crate::omnect_device_service_client::MockDeviceServiceClient;

        #[tokio::test]
        async fn process_pending_rollback_returns_ok_when_no_rollback_exists() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            clear_rollback!();
            let service_client = MockDeviceServiceClient::new();

            // This verifies the function accepts an owned MockDeviceServiceClient
            // and completes correctly when the rollback file is missing.
            let result = NetworkConfigService::process_pending_rollback(service_client).await;
            assert!(result.is_ok());
        }

        /// Writes a rollback record for `name` with a deadline `offset_secs` from now
        fn write_rollback(name: &str, offset_secs: i64) -> SystemTime {
            let now = SystemTime::now();
            let offset = Duration::from_secs(offset_secs.unsigned_abs());
            let rollback = Rollback {
                network_config: NetworkConfigRequest {
                    name: name.to_string(),
                    ..create_valid_static_config()
                },
                deadline: if offset_secs < 0 {
                    now - offset
                } else {
                    now + offset
                },
            };
            NetworkConfigService::write_rollback(&rollback).expect("failed to write rollback");
            rollback.deadline
        }

        fn reset_rollback_state() {
            clear_rollback!();
            *NetworkConfigService::rollback_state() = None;
            let _ = NetworkConfigService::setup_restart_receiver();
            fs::create_dir_all(network_dir()).expect("failed to create network dir");
        }

        #[tokio::test]
        async fn cancel_before_deadline_removes_rollback() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            let _ = write_rollback("cancel0", 60);

            NetworkConfigService::cancel_rollback();

            assert!(!NetworkConfigService::rollback_exists());
        }

        #[tokio::test]
        async fn cancel_after_deadline_keeps_rollback() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            let _ = write_rollback("cancel1", -1);

            NetworkConfigService::cancel_rollback();
            let kept = NetworkConfigService::rollback_exists();
            clear_rollback!();

            assert!(kept);
        }

        #[tokio::test]
        async fn cancel_during_rollback_keeps_rollback() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            let _ = write_rollback("cancel2", -1);
            let kept = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let kept_at_reload = kept.clone();
            let mut client = MockDeviceServiceClient::new();
            client.expect_reload_network().times(1).returning(move || {
                NetworkConfigService::cancel_rollback();
                kept_at_reload.store(
                    NetworkConfigService::rollback_exists(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                Box::pin(async { Ok(()) })
            });

            let result = NetworkConfigService::process_pending_rollback(client).await;
            marker::NETWORK_ROLLBACK_OCCURRED
                .clear()
                .expect("failed to clear marker");

            assert!(result.is_ok(), "{result:?}");
            assert!(kept.load(std::sync::atomic::Ordering::SeqCst));
            assert!(!NetworkConfigService::rollback_exists());
            assert!(NetworkConfigService::rollback_state().is_none());
        }

        #[tokio::test(start_paused = true)]
        async fn failed_reload_is_retried() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            let _ = write_rollback("retry0", -1);
            let mut client = MockDeviceServiceClient::new();
            let mut seq = mockall::Sequence::new();
            client
                .expect_reload_network()
                .times(1)
                .in_sequence(&mut seq)
                .returning(|| {
                    // A login while the rollback waits for the retry
                    NetworkConfigService::cancel_rollback();
                    Box::pin(async { Err(anyhow::anyhow!("reload failed")) })
                });
            client
                .expect_reload_network()
                .times(1)
                .in_sequence(&mut seq)
                .returning(|| Box::pin(async { Ok(()) }));

            let result = NetworkConfigService::process_pending_rollback(client).await;
            let occurred = marker::NETWORK_ROLLBACK_OCCURRED.exists();
            marker::NETWORK_ROLLBACK_OCCURRED
                .clear()
                .expect("failed to clear marker");

            assert!(result.is_ok(), "{result:?}");
            assert!(occurred);
            assert!(!NetworkConfigService::rollback_exists());
        }

        #[tokio::test]
        async fn cancel_while_task_waits_ignores_wall_clock() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            // The wall clock jumped past the deadline while the task waits
            let deadline = write_rollback("cancel3", -1);
            *NetworkConfigService::rollback_state() = Some(RollbackState::Waiting(deadline));

            NetworkConfigService::cancel_rollback();

            assert!(!NetworkConfigService::rollback_exists());
        }

        #[tokio::test]
        async fn create_rollback_is_refused_during_rollback() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            let deadline = write_rollback("cancel4", -1);
            *NetworkConfigService::rollback_state() = Some(RollbackState::Started(deadline));

            let result = NetworkConfigService::create_rollback(&create_valid_static_config());
            let record = NetworkConfigService::read_rollback();
            reset_rollback_state();

            assert!(result.is_err_and(|e| e.downcast_ref() == Some(&PendingRollback::Started)));
            assert_eq!(record.unwrap().unwrap().deadline, deadline);
        }

        #[tokio::test]
        async fn create_rollback_is_refused_while_rollback_waits() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            let deadline = write_rollback("cancel5", 60);
            *NetworkConfigService::rollback_state() = Some(RollbackState::Waiting(deadline));

            let result = NetworkConfigService::create_rollback(&create_valid_static_config());
            let record = NetworkConfigService::read_rollback();
            reset_rollback_state();

            assert!(result.is_err_and(|e| e.downcast_ref() == Some(&PendingRollback::Waiting)));
            assert_eq!(record.unwrap().unwrap().deadline, deadline);
        }

        #[tokio::test]
        async fn unparsable_rollback_is_removed() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            fs::write(network_rollback_file!(), "{").expect("failed to write rollback");

            let result =
                NetworkConfigService::process_pending_rollback(MockDeviceServiceClient::new())
                    .await;

            assert!(result.is_ok(), "{result:?}");
            assert!(!NetworkConfigService::rollback_exists());
        }

        #[tokio::test]
        async fn unreadable_rollback_is_kept() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            // Reading a directory fails with an IO error
            fs::create_dir(network_rollback_file!()).expect("failed to create dir");

            let result =
                NetworkConfigService::process_pending_rollback(MockDeviceServiceClient::new())
                    .await;
            let kept = NetworkConfigService::rollback_exists();
            fs::remove_dir(network_rollback_file!()).expect("failed to remove dir");

            assert!(result.is_err());
            assert!(kept);
        }

        #[tokio::test(start_paused = true)]
        async fn reload_that_keeps_failing_keeps_rollback() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            reset_rollback_state();
            let _ = write_rollback("retry1", -1);
            let mut client = MockDeviceServiceClient::new();
            client
                .expect_reload_network()
                .times(RELOAD_ATTEMPTS)
                .returning(|| Box::pin(async { Err(anyhow::anyhow!("reload failed")) }));

            let result = NetworkConfigService::process_pending_rollback(client).await;
            let kept = NetworkConfigService::rollback_exists();
            reset_rollback_state();

            assert!(result.is_err());
            assert!(kept);
        }
    }

    pub(super) mod restore_on_error {
        use super::*;
        use crate::omnect_device_service_client::{MockDeviceServiceClient, Status};
        use mockall::Sequence;

        const OLD_CONFIG: &str = "[Match]\nName=old\n";
        const OTHER_CONFIG: &str = "[Match]\nType=ether\n";
        const FIRST_RELOAD_ERROR: &str = "reload 0 failed";

        /// Removes the files of `name` from an earlier run, returns the config and backup path
        fn clean_files(name: &str) -> (PathBuf, PathBuf) {
            fs::create_dir_all(network_dir()).expect("failed to create network dir");
            let config_file = network_config_file!(name);
            let backup_file = network_backup_file!(name);
            let other_file = network_path!(format!("20-{name}.network"));
            for file in [
                &config_file,
                &backup_file,
                &network_no_config_marker!(name),
                &other_file,
            ] {
                NetworkConfigService::remove_if_exists(file).expect("failed to remove file");
            }
            (config_file, backup_file)
        }

        fn request(name: &str) -> NetworkConfigRequest {
            NetworkConfigRequest {
                name: name.to_string(),
                ..create_valid_static_config()
            }
        }

        /// Client whose reloads return `results` in this order, `true` meaning success
        pub(super) fn client_with_reloads(results: &[bool]) -> MockDeviceServiceClient {
            let mut client = MockDeviceServiceClient::new();
            let mut seq = Sequence::new();
            for (n, &ok) in results.iter().enumerate() {
                client
                    .expect_reload_network()
                    .times(1)
                    .in_sequence(&mut seq)
                    .returning(move || {
                        Box::pin(async move {
                            if ok {
                                Ok(())
                            } else {
                                Err(anyhow::anyhow!("reload {n} failed"))
                            }
                        })
                    });
            }
            client
        }

        /// Status that lists the interface `name` with its network file `file`
        fn status_with_interface(name: &str, file: &str) -> Status {
            serde_json::from_value(serde_json::json!({
                "NetworkStatus": {"network_status": [{
                    "online": true,
                    "ipv4": {"addrs": []},
                    "file": file,
                    "name": name,
                }]},
                "SystemInfo": {"fleet_id": null, "omnect_device_service_version": "0.46.1"},
                "UpdateValidationStatus": {"status": "Succeeded"},
            }))
            .expect("invalid status")
        }

        fn expect_status_with_interface(client: &mut MockDeviceServiceClient, name: &str) {
            expect_status_with_file(client, name, "/usr/lib/systemd/network/80-wired.network");
        }

        pub(super) fn expect_status_with_file(
            client: &mut MockDeviceServiceClient,
            name: &str,
            file: &str,
        ) {
            let (name, file) = (name.to_string(), file.to_string());
            client.expect_status().returning(move || {
                let status = status_with_interface(&name, &file);
                Box::pin(async move { Ok(status) })
            });
        }

        #[tokio::test]
        async fn failed_reload_restores_and_reloads_previous_config() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, backup_file) = clean_files("restore0");
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            let client = client_with_reloads(&[false, true]);

            let result =
                NetworkConfigService::set_network_config(&client, &request("restore0")).await;

            assert_eq!(result.unwrap_err().to_string(), FIRST_RELOAD_ERROR);
            assert_eq!(fs::read_to_string(&config_file).unwrap(), OLD_CONFIG);
            assert!(!backup_file.exists());
        }

        #[tokio::test]
        async fn failed_second_reload_returns_first_error() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, _) = clean_files("restore1");
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            let client = client_with_reloads(&[false, false]);

            let result =
                NetworkConfigService::set_network_config(&client, &request("restore1")).await;

            assert_eq!(result.unwrap_err().to_string(), FIRST_RELOAD_ERROR);
            assert_eq!(fs::read_to_string(&config_file).unwrap(), OLD_CONFIG);
        }

        #[tokio::test]
        async fn failed_reload_removes_config_without_backup() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, _) = clean_files("restore2");
            let mut client = client_with_reloads(&[false, true]);
            expect_status_with_interface(&mut client, "restore2");

            let result =
                NetworkConfigService::set_network_config(&client, &request("restore2")).await;

            assert!(result.is_err());
            assert!(!config_file.exists());
        }

        #[tokio::test]
        async fn backup_from_earlier_change_is_not_restored() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, backup_file) = clean_files("restore3");
            fs::write(&backup_file, OLD_CONFIG).expect("failed to write backup");
            let mut client = client_with_reloads(&[false, true]);
            expect_status_with_interface(&mut client, "restore3");

            let result =
                NetworkConfigService::set_network_config(&client, &request("restore3")).await;

            assert!(result.is_err());
            assert!(!config_file.exists());
            assert!(!backup_file.exists());
            assert!(!network_no_config_marker!("restore3").exists());
        }

        #[tokio::test]
        async fn successful_reload_keeps_new_config() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, backup_file) = clean_files("restore4");
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            let client = client_with_reloads(&[true]);

            let result =
                NetworkConfigService::set_network_config(&client, &request("restore4")).await;

            assert!(result.is_ok());
            let config = fs::read_to_string(&config_file).unwrap();
            assert!(config.contains("192.168.1.101/24"), "got: {config}");
            assert_eq!(fs::read_to_string(&backup_file).unwrap(), OLD_CONFIG);
        }

        fn server_ip_change(name: &str) -> NetworkConfigRequest {
            NetworkConfigRequest {
                is_server_addr: true,
                ip_changed: true,
                enable_rollback: Some(true),
                ..request(name)
            }
        }

        #[tokio::test]
        async fn rollback_record_is_written_before_reload() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let _ = NetworkConfigService::setup_restart_receiver();
            clear_rollback!();
            let (config_file, _) = clean_files("restore7");
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            let written = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let written_at_reload = written.clone();
            let mut client = MockDeviceServiceClient::new();
            client.expect_reload_network().times(1).returning(move || {
                written_at_reload.store(
                    NetworkConfigService::rollback_exists(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                Box::pin(async { Ok(()) })
            });

            let result =
                NetworkConfigService::set_network_config(&client, &server_ip_change("restore7"))
                    .await;
            clear_rollback!();

            assert!(result.is_ok(), "{result:?}");
            assert!(written.load(std::sync::atomic::Ordering::SeqCst));
        }

        #[tokio::test]
        async fn failed_reload_removes_rollback_record() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            clear_rollback!();
            let (config_file, _) = clean_files("restore8");
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            let written = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let written_at_reload = written.clone();
            let mut client = MockDeviceServiceClient::new();
            let mut seq = Sequence::new();
            client
                .expect_reload_network()
                .times(1)
                .in_sequence(&mut seq)
                .returning(move || {
                    written_at_reload.store(
                        NetworkConfigService::rollback_exists(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    Box::pin(async { Err(anyhow::anyhow!("reload failed")) })
                });
            client
                .expect_reload_network()
                .times(1)
                .in_sequence(&mut seq)
                .returning(|| Box::pin(async { Ok(()) }));

            let result =
                NetworkConfigService::set_network_config(&client, &server_ip_change("restore8"))
                    .await;

            assert!(result.is_err());
            assert!(written.load(std::sync::atomic::Ordering::SeqCst));
            assert!(!NetworkConfigService::rollback_exists());
        }

        /// Writes a rollback record with a deadline `offset_secs` from now
        fn write_rollback_record(offset_secs: i64) -> SystemTime {
            let offset = Duration::from_secs(offset_secs.unsigned_abs());
            let now = SystemTime::now();
            let rollback = Rollback {
                network_config: server_ip_change("running"),
                deadline: if offset_secs < 0 {
                    now - offset
                } else {
                    now + offset
                },
            };
            NetworkConfigService::write_rollback(&rollback).expect("failed to write rollback");
            rollback.deadline
        }

        /// A change is refused and leaves the files of the pending rollback alone. The mock
        /// client has no expectations, so the change must not call omnect-device-service.
        async fn assert_change_refused(
            name: &str,
            request: NetworkConfigRequest,
            offset_secs: i64,
            state: fn(SystemTime) -> Option<RollbackState>,
            expected: &PendingRollback,
        ) {
            let (config_file, backup_file) = clean_files(name);
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            fs::write(&backup_file, OTHER_CONFIG).expect("failed to write backup");
            let deadline = write_rollback_record(offset_secs);
            *NetworkConfigService::rollback_state() = state(deadline);

            let result =
                NetworkConfigService::set_network_config(&MockDeviceServiceClient::new(), &request)
                    .await;
            let record = NetworkConfigService::read_rollback();
            clear_rollback!();
            *NetworkConfigService::rollback_state() = None;

            assert!(result.is_err_and(|e| e.downcast_ref() == Some(expected)));
            assert_eq!(record.unwrap().unwrap().deadline, deadline);
            assert_eq!(fs::read_to_string(&config_file).unwrap(), OLD_CONFIG);
            assert_eq!(fs::read_to_string(&backup_file).unwrap(), OTHER_CONFIG);
        }

        #[tokio::test]
        async fn change_during_rollback_is_refused() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            assert_change_refused(
                "refuse0",
                request("refuse0"),
                -1,
                |deadline| Some(RollbackState::Started(deadline)),
                &PendingRollback::Started,
            )
            .await;
        }

        #[tokio::test]
        async fn change_after_deadline_is_refused() {
            // The rollback task has not read the record yet
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            assert_change_refused(
                "refuse1",
                request("refuse1"),
                -1,
                |_| None,
                &PendingRollback::Started,
            )
            .await;
        }

        #[tokio::test]
        async fn change_while_rollback_waits_is_refused() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            assert_change_refused(
                "refuse2",
                request("refuse2"),
                60,
                |deadline| Some(RollbackState::Waiting(deadline)),
                &PendingRollback::Waiting,
            )
            .await;
        }

        #[tokio::test]
        async fn change_with_rollback_while_rollback_waits_is_refused() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            assert_change_refused(
                "refuse3",
                server_ip_change("refuse3"),
                60,
                |deadline| Some(RollbackState::Waiting(deadline)),
                &PendingRollback::Waiting,
            )
            .await;
        }

        #[tokio::test]
        async fn change_before_rollback_task_reads_record_is_refused() {
            // e.g. right after a start of the process
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            assert_change_refused(
                "refuse4",
                request("refuse4"),
                60,
                |_| None,
                &PendingRollback::Waiting,
            )
            .await;
        }

        #[tokio::test]
        async fn change_while_other_change_runs_is_refused() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, backup_file) = clean_files("busy0");
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            let entered = std::sync::Arc::new(tokio::sync::Notify::new());
            let release = std::sync::Arc::new(tokio::sync::Notify::new());
            let mut client = MockDeviceServiceClient::new();
            let (entered_at_reload, release_at_reload) = (entered.clone(), release.clone());
            client.expect_reload_network().times(1).returning(move || {
                let (entered, release) = (entered_at_reload.clone(), release_at_reload.clone());
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                })
            });

            // The second change starts while the first one waits for its reload
            let request = request("busy0");
            let first = NetworkConfigService::set_network_config(&client, &request);
            let second = async {
                entered.notified().await;
                let result = NetworkConfigService::set_network_config(
                    &MockDeviceServiceClient::new(),
                    &request,
                )
                .await;
                release.notify_one();
                result
            };
            let (first, second) = tokio::join!(first, second);

            assert!(first.is_ok(), "{first:?}");
            assert!(second.is_err_and(|e| e.downcast_ref() == Some(&ChangeInProgress)));
            assert_eq!(fs::read_to_string(&backup_file).unwrap(), OLD_CONFIG);
        }

        #[test]
        fn rollback_without_own_config_removes_config() {
            let (config_file, _) = clean_files("restore5");
            fs::write(&config_file, OLD_CONFIG).expect("failed to write config");
            fs::write(network_no_config_marker!("restore5"), "").expect("failed to write marker");

            NetworkConfigService::rollback_network_config("restore5").expect("rollback failed");

            assert!(!config_file.exists());
            assert!(!network_no_config_marker!("restore5").exists());
        }

        #[tokio::test]
        async fn unknown_interface_is_rejected() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, _) = clean_files("*");
            let mut client = MockDeviceServiceClient::new();
            expect_status_with_interface(&mut client, "eth0");

            let result = NetworkConfigService::set_network_config(&client, &request("*")).await;

            assert!(result.is_err());
            assert!(!config_file.exists());
            assert!(!network_no_config_marker!("*").exists());
        }

        /// Writes another config file in the network directory that matches `name`
        fn write_other_config(name: &str) -> PathBuf {
            let other_file = network_path!(format!("20-{name}.network"));
            fs::write(&other_file, OTHER_CONFIG).expect("failed to write other config");
            other_file
        }

        #[tokio::test]
        async fn failed_reload_keeps_other_config_as_only_config() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, _) = clean_files("restore10");
            let mut client = client_with_reloads(&[false, true]);
            expect_status_with_interface(&mut client, "restore10");
            let other_file = write_other_config("restore10");

            let result =
                NetworkConfigService::set_network_config(&client, &request("restore10")).await;

            assert!(result.is_err());
            assert!(!config_file.exists());
            assert_eq!(fs::read_to_string(&other_file).unwrap(), OTHER_CONFIG);
        }

        #[tokio::test]
        async fn rollback_keeps_other_config_as_only_config() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let (config_file, _) = clean_files("restore11");
            let mut client = client_with_reloads(&[true]);
            expect_status_with_interface(&mut client, "restore11");
            let other_file = write_other_config("restore11");

            NetworkConfigService::set_network_config(&client, &request("restore11"))
                .await
                .expect("set network config failed");
            NetworkConfigService::rollback_network_config("restore11").expect("rollback failed");

            assert!(!config_file.exists());
            assert_eq!(fs::read_to_string(&other_file).unwrap(), OTHER_CONFIG);
        }

        #[test]
        fn second_rollback_keeps_restored_config() {
            let (config_file, backup_file) = clean_files("restore6");
            fs::write(&config_file, "[Match]\nName=new\n").expect("failed to write config");
            fs::write(&backup_file, OLD_CONFIG).expect("failed to write backup");

            NetworkConfigService::rollback_network_config("restore6").expect("rollback failed");
            NetworkConfigService::rollback_network_config("restore6").expect("rollback failed");

            assert_eq!(fs::read_to_string(&config_file).unwrap(), OLD_CONFIG);
        }
    }

    mod base_config {
        use super::*;
        use restore_on_error::{client_with_reloads, expect_status_with_file};

        const DHCP_OPTIONS: &str = "[DHCP]\nRouteMetric=10\nClientIdentifier=mac\n";

        fn clean_files(name: &str) -> PathBuf {
            fs::create_dir_all(network_dir()).expect("failed to create network dir");
            for file in [network_backup_file!(name), network_no_config_marker!(name)] {
                NetworkConfigService::remove_if_exists(&file).expect("failed to remove file");
            }
            let config_file = network_config_file!(name);
            NetworkConfigService::remove_if_exists(&config_file).expect("failed to remove file");
            config_file
        }

        fn dhcp_request(name: &str) -> NetworkConfigRequest {
            NetworkConfigRequest {
                name: name.to_string(),
                ..create_valid_dhcp_config()
            }
        }

        #[tokio::test]
        async fn config_keeps_options_of_system_file_and_rollback_removes_it() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let config_file = clean_files("base0");
            let system_dir = &crate::config::AppConfig::get().paths.system_network_dir;
            fs::create_dir_all(system_dir).expect("failed to create system network dir");
            fs::write(
                system_dir.join("80-base0.network"),
                format!("[Match]\nType=wlan\n\n[Network]\nDHCP=yes\n\n{DHCP_OPTIONS}"),
            )
            .expect("failed to write system config");
            let mut client = client_with_reloads(&[true]);
            expect_status_with_file(
                &mut client,
                "base0",
                "/usr/lib/systemd/network/80-base0.network",
            );

            NetworkConfigService::set_network_config(&client, &dhcp_request("base0"))
                .await
                .expect("set network config failed");

            assert_eq!(
                fs::read_to_string(&config_file).unwrap(),
                format!("[Match]\nName=base0\n\n[Network]\nDHCP=yes\n\n{DHCP_OPTIONS}")
            );
            NetworkConfigService::rollback_network_config("base0").expect("rollback failed");
            assert!(!config_file.exists());
        }

        #[tokio::test]
        async fn config_keeps_options_of_own_file_and_failed_reload_restores_it() {
            let _lock = ROLLBACK_FILE_LOCK.lock().await;
            let config_file = clean_files("base1");
            let own_config =
                format!("[Match]\nName=base1\n\n[Network]\nAddress=10.0.0.2/24\n\n{DHCP_OPTIONS}");
            fs::write(&config_file, &own_config).expect("failed to write config");

            NetworkConfigService::set_network_config(
                &client_with_reloads(&[true]),
                &dhcp_request("base1"),
            )
            .await
            .expect("set network config failed");

            assert_eq!(
                fs::read_to_string(&config_file).unwrap(),
                format!("[Match]\nName=base1\n\n[Network]\nDHCP=yes\n\n{DHCP_OPTIONS}")
            );

            fs::write(&config_file, &own_config).expect("failed to write config");
            let failing = client_with_reloads(&[false, true]);

            let result =
                NetworkConfigService::set_network_config(&failing, &dhcp_request("base1")).await;

            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&config_file).unwrap(), own_config);
        }
    }

    mod path_traversal {
        use super::*;
        use crate::omnect_device_service_client::MockDeviceServiceClient;

        fn config_with_name(name: &str) -> NetworkConfigRequest {
            NetworkConfigRequest {
                name: name.to_string(),
                ..create_valid_dhcp_config()
            }
        }

        #[tokio::test]
        async fn rejects_parent_directory_traversal() {
            let client = MockDeviceServiceClient::new();
            let result =
                NetworkConfigService::set_network_config(&client, &config_with_name("../etc/foo"))
                    .await;
            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("path separators"));
        }

        #[tokio::test]
        async fn rejects_absolute_path() {
            let client = MockDeviceServiceClient::new();
            let result =
                NetworkConfigService::set_network_config(&client, &config_with_name("/tmp/evil"))
                    .await;
            assert!(result.is_err());
        }

        #[tokio::test]
        async fn rejects_dotdot_only() {
            let client = MockDeviceServiceClient::new();
            let result =
                NetworkConfigService::set_network_config(&client, &config_with_name("..")).await;
            assert!(result.is_err());
        }

        #[test]
        fn accepts_valid_interface_names() {
            for name in ["eth0", "wlan0", "enp3s0", "br-lan", "eth0.100"] {
                let p = Path::new(name);
                assert!(
                    p.file_name().is_some_and(|f| f == name),
                    "valid name '{name}' was incorrectly rejected"
                );
            }
        }
    }

    mod serde {
        use super::*;

        #[test]
        fn network_config_serializes_with_camel_case() {
            let config = create_valid_dhcp_config();
            let json = serde_json::to_string(&config).expect("failed to serialize");

            assert!(json.contains("\"isServerAddr\""));
            assert!(json.contains("\"ipChanged\""));
            assert!(json.contains("\"previousIp\""));
        }

        #[test]
        fn network_config_deserializes_from_camel_case() {
            let json = r#"{
                "isServerAddr": false,
                "ipChanged": false,
                "name": "eth0",
                "dhcp": true,
                "previousIp": "192.168.1.100",
                "gateway": [],
                "dns": []
            }"#;

            let config: NetworkConfigRequest =
                serde_json::from_str(json).expect("failed to deserialize");

            assert_eq!(config.name, "eth0");
            assert!(config.dhcp);
            assert_eq!(config.previous_ip, Some("192.168.1.100".to_string()));
        }

        #[test]
        fn request_includes_enable_rollback_field() {
            let request = create_valid_dhcp_config();
            let json = serde_json::to_string(&request).expect("failed to serialize");
            assert!(json.contains("\"enableRollback\""));
        }
    }
}
