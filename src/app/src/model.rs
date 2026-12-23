use serde::{Deserialize, Serialize};

use crate::types::{
    DeviceOperationState, FactoryReset, HealthcheckInfo, NetworkChangeState, NetworkFormState,
    NetworkStatus, OnlineStatus, OverlaySpinnerState, SystemInfo, TimeoutSettings, Timeouts,
    UpdateManifest, UpdateValidationStatus, UploadState, WifiState,
};

/// Trait for types that can handle error messages
///
/// This allows HTTP helper functions to work with Model without directly depending on it.
pub trait ModelErrorHandler {
    fn set_error(&mut self, error: String);
    fn set_background_error(&mut self, error: String);
}

/// Application Model - the complete state
/// Also serves as the `ViewModel` when serialized (`auth_token` is excluded)
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    // Device state
    pub system_info: Option<SystemInfo>,
    pub network_status: Option<NetworkStatus>,
    pub online_status: Option<OnlineStatus>,
    pub factory_reset: Option<FactoryReset>,
    pub update_validation_status: Option<UpdateValidationStatus>,
    pub update_manifest: Option<UpdateManifest>,
    pub timeouts: Option<Timeouts>,
    pub healthcheck: Option<HealthcheckInfo>,

    // User-configurable timeout settings
    pub timeout_settings: TimeoutSettings,

    // Authentication state
    /// Auth token for API requests
    pub auth_token: Option<String>,
    pub is_authenticated: bool,
    pub requires_password_set: bool,
    /// A logout or password update runs. The backend ends the session tokens during the
    /// request and closes the WebSocket.
    pub is_ending_session: bool,

    // UI state
    pub is_loading: bool,
    pub error_message: Option<String>,
    /// Error of work the user did not start (e.g. a WebSocket update or a poll). Kept apart
    /// from `error_message`, so it does not end the loading state of a running user action.
    pub background_error_message: Option<String>,
    pub success_message: Option<String>,

    // WebSocket state
    pub is_connected: bool,

    // Device operation state (reboot/factory reset reconnection)
    pub device_operation_state: DeviceOperationState,
    pub reconnection_attempt: u32,
    pub device_went_offline: bool,

    // Network change state (IP change detection and polling)
    pub network_change_state: NetworkChangeState,

    // Network form state
    pub network_form_state: NetworkFormState,

    // Network form dirty flag (tracks unsaved changes)
    pub network_form_dirty: bool,

    // Browser hostname
    pub browser_hostname: Option<String>,

    // Current connection adapter name
    pub current_connection_adapter: Option<String>,

    // Network rollback modal state
    pub should_show_rollback_modal: bool,
    pub default_rollback_enabled: bool,

    // Version mismatch state (derived from healthcheck)
    pub version_mismatch: bool,
    pub version_mismatch_message: Option<String>,

    // Firmware upload state
    pub firmware_upload_state: UploadState,

    // Overlay spinner state
    pub overlay_spinner: OverlaySpinnerState,

    // WiFi state
    pub wifi_state: WifiState,
    // Number of availability checks in a row that found the WiFi service not (yet) running
    pub wifi_availability_retries: u32,
    // Ids of the last WiFi status request sent and the last one applied; an older answer is
    // dropped. Kept outside `WifiState` so a new `Ready` state does not reset them.
    pub wifi_status_request_id: u64,
    pub wifi_status_applied_id: u64,
    // Id of the current connect poll; a tick of an older poll is dropped
    pub wifi_connect_poll_id: u64,
    // Last status request id sent before a connect poll timed out
    pub wifi_connect_timeout_request_id: u64,
    // Last status request id sent before wcs accepted the running connect; `None` until then
    pub wifi_connect_accepted_request_id: Option<u64>,
}

impl Model {
    /// Invalidate the current session (logout)
    pub fn invalidate_session(&mut self) {
        self.is_authenticated = false;
        self.auth_token = None;
        self.is_ending_session = false;
        // The device can reboot before the next login, and the acked flags of the new boot
        // would show these results as new. The WebSocket sends the current ones after the login.
        if let Some(factory_reset) = &mut self.factory_reset {
            factory_reset.result = None;
        }
        self.update_validation_status = None;
    }

    /// Start a loading operation (sets `is_loading=true`, clears error)
    pub fn start_loading(&mut self) {
        self.is_loading = true;
        self.error_message = None;
    }

    /// Stop loading and clear error
    pub fn stop_loading(&mut self) {
        self.is_loading = false;
        self.error_message = None;
    }

    /// Set an error message and stop loading
    pub fn set_error(&mut self, error: String) {
        self.is_loading = false;
        self.error_message = Some(error);
    }

    /// Set the error of a background task, without touching the state of user actions
    pub fn set_background_error(&mut self, error: String) {
        self.background_error_message = Some(error);
    }

    /// Set an error message, stop loading, and return a render command
    ///
    /// This is a convenience method that combines `set_error()` with `render()`,
    /// which is a very common pattern throughout the codebase.
    pub fn set_error_and_render(
        &mut self,
        error: String,
    ) -> crux_core::Command<crate::Effect, crate::events::Event> {
        self.set_error(error);
        crux_core::render::render()
    }

    /// Clear the error message without affecting the loading state.
    pub fn clear_error(&mut self) {
        self.error_message = None;
    }

    /// Update current connection adapter based on `browser_hostname` and `network_status`
    pub fn update_current_connection_adapter(&mut self) {
        self.current_connection_adapter = self
            .network_status
            .as_ref()
            .and_then(|status| status.current_connection_adapter(self.browser_hostname.as_deref()))
            .map(|adapter| adapter.name.clone());
    }

    /// Check if the given adapter name matches the current connection adapter
    #[must_use]
    pub fn is_current_adapter(&self, name: &str) -> bool {
        self.current_connection_adapter
            .as_ref()
            .is_some_and(|current| current == name)
    }
}

impl ModelErrorHandler for Model {
    fn set_error(&mut self, error: String) {
        Self::set_error(self, error);
    }

    fn set_background_error(&mut self, error: String) {
        Self::set_background_error(self, error);
    }
}
