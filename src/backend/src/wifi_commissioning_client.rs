#![cfg_attr(feature = "mock", allow(dead_code, unused_imports))]

use crate::{
    http_client::{send_with_timeout, unix_socket_client},
    version::version_info,
};
use anyhow::{Context, Result};
use log::info;
#[cfg(feature = "mock")]
use mockall::automock;
pub use omnect_ui_core::types::{
    WifiAvailability, WifiConnectRequest, WifiConnectResponse, WifiDisconnectResponse,
    WifiForgetRequest, WifiForgetResponse, WifiSavedNetworksResponse, WifiScanResultsResponse,
    WifiScanStartedResponse, WifiServiceInfoResponse, WifiStatusResponse,
};
use reqwest::{Client, RequestBuilder};
use serde::Serialize;
use std::{
    fmt::Debug,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use trait_variant::make;

// --- Client trait ---

#[make(Send)]
#[cfg_attr(feature = "mock", automock)]
pub trait WifiCommissioningClient {
    async fn scan(&self) -> Result<WifiScanStartedResponse>;
    async fn scan_results(&self) -> Result<WifiScanResultsResponse>;
    async fn connect(&self, request: WifiConnectRequest) -> Result<WifiConnectResponse>;
    async fn disconnect(&self) -> Result<WifiDisconnectResponse>;
    async fn status(&self) -> Result<WifiStatusResponse>;
    async fn saved_networks(&self) -> Result<WifiSavedNetworksResponse>;
    async fn forget_network(&self, request: WifiForgetRequest) -> Result<WifiForgetResponse>;
    async fn service_info(&self) -> Result<WifiServiceInfoResponse>;
}

#[cfg(feature = "mock")]
impl Clone for MockWifiCommissioningClient {
    fn clone(&self) -> Self {
        Self::new()
    }
}

// --- Client implementation ---

// wifi-commissioning-service answers each request from its own state or after a few requests to
// wpa_supplicant; it runs scan and connect in the background. It sends its requests to
// wpa_supplicant one at a time, and some of them wait for the answer without a timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct WifiCommissioningServiceClient {
    client: Client,
    timeout: Duration,
}

impl WifiCommissioningServiceClient {
    const SCAN_ENDPOINT: &str = "/api/v1/scan";
    const SCAN_RESULTS_ENDPOINT: &str = "/api/v1/scan/results";
    const CONNECT_ENDPOINT: &str = "/api/v1/connect";
    const DISCONNECT_ENDPOINT: &str = "/api/v1/disconnect";
    const STATUS_ENDPOINT: &str = "/api/v1/status";
    const NETWORKS_ENDPOINT: &str = "/api/v1/networks";
    const FORGET_ENDPOINT: &str = "/api/v1/networks/forget";
    const SERVICE_INFO_ENDPOINT: &str = "/api/v1/service-info";

    // Tracks the released wifi-commissioning-service tag. Raise it together with a released tag.
    const REQUIRED_CLIENT_VERSION: &str = ">=0.2.1";

    /// Returns the availability and, when the service gave no usable version, the cause.
    pub async fn check_availability(&self) -> (WifiAvailability, Option<String>) {
        Self::availability(self.service_info().await)
    }

    fn availability(probe: Result<WifiServiceInfoResponse>) -> (WifiAvailability, Option<String>) {
        let unknown_version = WifiAvailability::Unavailable {
            socket_present: true,
            version_info: None,
        };

        // A service without the service-info endpoint answers 404, which ends up here.
        let info = match probe {
            Ok(info) => info,
            Err(e) => {
                return (
                    unknown_version,
                    Some(format!("service-info probe failed: {e:#}")),
                );
            }
        };

        let version_info = match version_info(Self::REQUIRED_CLIENT_VERSION, &info.version) {
            Ok(version_info) => version_info,
            Err(e) => {
                return (
                    unknown_version,
                    Some(format!("service version check failed: {e:#}")),
                );
            }
        };

        if version_info.mismatch {
            log::warn!(
                "WiFi service version '{}' does not satisfy {}",
                info.version,
                Self::REQUIRED_CLIENT_VERSION
            );
            return (
                WifiAvailability::Unavailable {
                    socket_present: true,
                    version_info: Some(version_info),
                },
                None,
            );
        }

        if info.interface_name.is_empty() {
            log::error!("WiFi service reported no interface name");
            return (
                WifiAvailability::Unavailable {
                    socket_present: true,
                    version_info: Some(version_info),
                },
                None,
            );
        }

        log::info!(
            "WiFi service available (version {}, interface {}, BLE {})",
            info.version,
            info.interface_name,
            if info.ble_enabled {
                "enabled"
            } else {
                "disabled"
            }
        );

        (
            WifiAvailability::Available {
                version: info.version,
                interface_name: info.interface_name,
            },
            None,
        )
    }

    /// Try to create a client. Returns `None` if the socket does not exist.
    #[must_use]
    pub fn try_new(socket_path: &Path) -> Option<Self> {
        let path_str = socket_path.to_string_lossy();

        if !socket_path.exists() {
            log::debug!("WiFi socket not found at {path_str}");
            return None;
        }

        match unix_socket_client(&path_str) {
            Ok(client) => {
                log::debug!("WiFi commissioning client created for socket {path_str}");
                Some(Self {
                    client,
                    timeout: REQUEST_TIMEOUT,
                })
            }
            Err(e) => {
                log::error!("Failed to create WiFi socket client at {path_str}: {e:#}");
                None
            }
        }
    }

    fn build_url(path: &str) -> String {
        let normalized = path.trim_start_matches('/');
        format!("http://localhost/{normalized}")
    }

    async fn get(&self, path: &str) -> Result<String> {
        let url = Self::build_url(path);
        info!("WiFi GET {url}");

        self.send(self.client.get(&url), &format!("WiFi GET {url}"))
            .await
    }

    async fn post(&self, path: &str) -> Result<String> {
        let url = Self::build_url(path);
        info!("WiFi POST {url}");

        self.send(self.client.post(&url), &format!("WiFi POST {url}"))
            .await
    }

    async fn post_json(&self, path: &str, body: impl Debug + Serialize) -> Result<String> {
        let url = Self::build_url(path);
        info!("WiFi POST {url} with body: {body:?}");

        self.send(
            self.client.post(&url).json(&body),
            &format!("WiFi POST {url}"),
        )
        .await
    }

    async fn send(&self, request: RequestBuilder, description: &str) -> Result<String> {
        send_with_timeout(
            request,
            description,
            "wifi-commissioning-service",
            self.timeout,
        )
        .await
    }
}

impl WifiCommissioningClient for WifiCommissioningServiceClient {
    async fn scan(&self) -> Result<WifiScanStartedResponse> {
        let body = self.post(Self::SCAN_ENDPOINT).await?;
        serde_json::from_str(&body).context("failed to parse scan response")
    }

    async fn scan_results(&self) -> Result<WifiScanResultsResponse> {
        let body = self.get(Self::SCAN_RESULTS_ENDPOINT).await?;
        serde_json::from_str(&body).context("failed to parse scan results")
    }

    async fn connect(&self, request: WifiConnectRequest) -> Result<WifiConnectResponse> {
        let body = self.post_json(Self::CONNECT_ENDPOINT, request).await?;
        serde_json::from_str(&body).context("failed to parse connect response")
    }

    async fn disconnect(&self) -> Result<WifiDisconnectResponse> {
        let body = self.post(Self::DISCONNECT_ENDPOINT).await?;
        serde_json::from_str(&body).context("failed to parse disconnect response")
    }

    async fn status(&self) -> Result<WifiStatusResponse> {
        let body = self.get(Self::STATUS_ENDPOINT).await?;
        serde_json::from_str(&body).context("failed to parse status response")
    }

    async fn saved_networks(&self) -> Result<WifiSavedNetworksResponse> {
        let body = self.get(Self::NETWORKS_ENDPOINT).await?;
        serde_json::from_str(&body).context("failed to parse saved networks response")
    }

    async fn forget_network(&self, request: WifiForgetRequest) -> Result<WifiForgetResponse> {
        let body = self.post_json(Self::FORGET_ENDPOINT, request).await?;
        serde_json::from_str(&body).context("failed to parse forget response")
    }

    async fn service_info(&self) -> Result<WifiServiceInfoResponse> {
        // Probed again while the service is missing, so skip the request log of `get`.
        let url = Self::build_url(Self::SERVICE_INFO_ENDPOINT);
        let body = self
            .send(self.client.get(&url), &format!("WiFi GET {url}"))
            .await?;
        serde_json::from_str(&body).context("failed to parse service info response")
    }
}

// --- Shared service state ---

// wifi-commissioning-service can start after omnect-ui. Limits how often a request for the
// availability probes the service again.
const PROBE_INTERVAL: Duration = Duration::from_secs(5);

/// Client and availability of wifi-commissioning-service, shared by all workers.
///
/// While the service is missing or does not answer, `availability` probes it again, at most
/// once per `PROBE_INTERVAL`. A version mismatch, an empty interface name and an available
/// service are final until omnect-ui restarts.
pub struct WifiService {
    socket_path: PathBuf,
    state: Mutex<WifiServiceState>,
}

struct WifiServiceState {
    client: Option<WifiCommissioningServiceClient>,
    availability: WifiAvailability,
    last_probe: Option<Instant>,
}

impl WifiService {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            state: Mutex::new(WifiServiceState {
                client: None,
                availability: WifiAvailability::Unavailable {
                    socket_present: false,
                    version_info: None,
                },
                last_probe: None,
            }),
        }
    }

    pub async fn client(&self) -> Option<WifiCommissioningServiceClient> {
        self.state.lock().await.client.clone()
    }

    pub async fn availability(&self) -> WifiAvailability {
        let first_probe = {
            let mut state = self.state.lock().await;
            if !needs_probe(&state.availability, state.last_probe, Instant::now()) {
                return state.availability.clone();
            }
            state.last_probe.replace(Instant::now()).is_none()
        };

        // Probe without the lock: it can take up to the request timeout.
        let (client, availability, cause) = self.probe().await;

        let mut state = self.state.lock().await;
        // A probe that started earlier and ended later must not replace a final result.
        if is_retryable(&state.availability) {
            // The service is probed again while it is missing: log only a change.
            if first_probe || state.availability != availability {
                match (&availability, &cause) {
                    // Devices without WiFi have no socket on every start.
                    (
                        WifiAvailability::Unavailable {
                            socket_present: false,
                            ..
                        },
                        Some(cause),
                    ) => info!("WiFi service unavailable: {cause}"),
                    (_, Some(cause)) => log::warn!("WiFi service unavailable: {cause}"),
                    (_, None) => info!("WiFi availability: {availability:?}"),
                }
            }
            state.client = client;
            state.availability = availability;
        }
        state.availability.clone()
    }

    async fn probe(
        &self,
    ) -> (
        Option<WifiCommissioningServiceClient>,
        WifiAvailability,
        Option<String>,
    ) {
        let Some(client) = WifiCommissioningServiceClient::try_new(&self.socket_path) else {
            return (
                None,
                WifiAvailability::Unavailable {
                    socket_present: false,
                    version_info: None,
                },
                Some(format!("socket {} not found", self.socket_path.display())),
            );
        };

        let (availability, cause) = client.check_availability().await;

        if matches!(availability, WifiAvailability::Available { .. }) {
            (Some(client), availability, cause)
        } else {
            (None, availability, cause)
        }
    }
}

/// The socket is missing or the service gave no usable version: it may still be starting.
const fn is_retryable(availability: &WifiAvailability) -> bool {
    matches!(
        availability,
        WifiAvailability::Unavailable {
            version_info: None,
            ..
        }
    )
}

fn needs_probe(availability: &WifiAvailability, last_probe: Option<Instant>, now: Instant) -> bool {
    is_retryable(availability)
        && last_probe.is_none_or(|last| now.duration_since(last) >= PROBE_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod build_url {
        use super::*;

        #[test]
        fn normalizes_path_with_leading_slash() {
            let url = WifiCommissioningServiceClient::build_url("/api/v1/scan");
            assert_eq!(url, "http://localhost/api/v1/scan");
        }

        #[test]
        fn normalizes_path_without_leading_slash() {
            let url = WifiCommissioningServiceClient::build_url("api/v1/scan");
            assert_eq!(url, "http://localhost/api/v1/scan");
        }
    }

    mod dto_serialization {
        use super::*;

        #[test]
        fn connect_request_serializes_correctly() {
            let req = WifiConnectRequest {
                ssid: "MyNetwork".to_string(),
                psk: "a".repeat(64),
            };
            let json = serde_json::to_string(&req).unwrap();
            assert!(json.contains("\"ssid\":\"MyNetwork\""));
            assert!(json.contains("\"psk\":\""));
        }

        #[test]
        fn forget_request_serializes_correctly() {
            let req = WifiForgetRequest {
                ssid: "OldNetwork".to_string(),
            };
            let json = serde_json::to_string(&req).unwrap();
            assert!(json.contains("\"ssid\":\"OldNetwork\""));
        }

        #[test]
        fn status_response_deserializes_with_all_fields() {
            let json = r#"{"status":"ok","state":"connected","ssid":"MyNet","ip_address":"192.168.1.100","interface_name":"wlan0"}"#;
            let resp: WifiStatusResponse = serde_json::from_str(json).unwrap();
            assert_eq!(resp.state, "connected");
            assert_eq!(resp.ssid.as_deref(), Some("MyNet"));
            assert_eq!(resp.ip_address.as_deref(), Some("192.168.1.100"));
            assert_eq!(resp.interface_name.as_deref(), Some("wlan0"));
        }

        #[test]
        fn status_response_deserializes_without_optional_fields() {
            let json = r#"{"status":"ok","state":"idle","ssid":null,"ip_address":null,"interface_name":"wlan0"}"#;
            let resp: WifiStatusResponse = serde_json::from_str(json).unwrap();
            assert_eq!(resp.state, "idle");
            assert!(resp.ssid.is_none());
            assert!(resp.ip_address.is_none());
            assert_eq!(resp.interface_name.as_deref(), Some("wlan0"));
        }

        #[test]
        fn scan_results_deserializes_network_list() {
            let json = r#"{"status":"ok","state":"finished","networks":[{"ssid":"Net1","mac":"aa:bb:cc:dd:ee:ff","ch":6,"rssi":-55}]}"#;
            let resp: WifiScanResultsResponse = serde_json::from_str(json).unwrap();
            assert_eq!(resp.state, "finished");
            assert_eq!(resp.networks.len(), 1);
            assert_eq!(resp.networks[0].ssid, "Net1");
            assert_eq!(resp.networks[0].ch, 6);
            assert_eq!(resp.networks[0].rssi, -55);
        }

        #[test]
        fn saved_networks_deserializes_with_flags() {
            let json = r#"{"status":"ok","networks":[{"ssid":"Home","flags":"[CURRENT]"},{"ssid":"Work","flags":""}]}"#;
            let resp: WifiSavedNetworksResponse = serde_json::from_str(json).unwrap();
            assert_eq!(resp.networks.len(), 2);
            assert_eq!(resp.networks[0].flags, "[CURRENT]");
            assert_eq!(resp.networks[1].flags, "");
        }
    }

    mod try_new {
        use super::*;

        #[test]
        fn returns_none_for_nonexistent_socket() {
            let result =
                WifiCommissioningServiceClient::try_new(Path::new("/tmp/nonexistent.sock"));
            assert!(result.is_none());
        }
    }

    mod constants {
        use super::*;

        #[test]
        fn api_endpoints_are_correctly_defined() {
            assert_eq!(
                WifiCommissioningServiceClient::SCAN_ENDPOINT,
                "/api/v1/scan"
            );
            assert_eq!(
                WifiCommissioningServiceClient::SCAN_RESULTS_ENDPOINT,
                "/api/v1/scan/results"
            );
            assert_eq!(
                WifiCommissioningServiceClient::CONNECT_ENDPOINT,
                "/api/v1/connect"
            );
            assert_eq!(
                WifiCommissioningServiceClient::DISCONNECT_ENDPOINT,
                "/api/v1/disconnect"
            );
            assert_eq!(
                WifiCommissioningServiceClient::STATUS_ENDPOINT,
                "/api/v1/status"
            );
            assert_eq!(
                WifiCommissioningServiceClient::NETWORKS_ENDPOINT,
                "/api/v1/networks"
            );
            assert_eq!(
                WifiCommissioningServiceClient::FORGET_ENDPOINT,
                "/api/v1/networks/forget"
            );
            assert_eq!(
                WifiCommissioningServiceClient::SERVICE_INFO_ENDPOINT,
                "/api/v1/service-info"
            );
        }
    }

    mod availability {
        use super::*;
        use omnect_ui_core::types::VersionInfo;

        fn service_info(version: &str, interface_name: &str) -> WifiServiceInfoResponse {
            WifiServiceInfoResponse {
                ble_enabled: true,
                interface_name: interface_name.to_string(),
                version: version.to_string(),
            }
        }

        fn unavailable(version_info: Option<VersionInfo>) -> WifiAvailability {
            WifiAvailability::Unavailable {
                socket_present: true,
                version_info,
            }
        }

        fn version(current: &str, mismatch: bool) -> VersionInfo {
            VersionInfo {
                required: ">=0.2.1".to_string(),
                current: current.to_string(),
                mismatch,
            }
        }

        #[test]
        fn probe_error_has_no_version() {
            let probe = Err(anyhow::anyhow!("404 Not Found"));
            let (availability, cause) = WifiCommissioningServiceClient::availability(probe);
            assert_eq!(availability, unavailable(None));
            assert!(cause.is_some_and(|c| c.contains("404 Not Found")));
        }

        #[test]
        fn older_version_is_a_mismatch() {
            let probe = Ok(service_info("0.1.9", "wlan0"));
            assert_eq!(
                WifiCommissioningServiceClient::availability(probe).0,
                unavailable(Some(version("0.1.9", true)))
            );
        }

        #[test]
        fn version_that_does_not_parse_has_no_version() {
            let probe = Ok(service_info("x", "wlan0"));
            let (availability, cause) = WifiCommissioningServiceClient::availability(probe);
            assert_eq!(availability, unavailable(None));
            assert!(cause.is_some());
        }

        #[test]
        fn empty_interface_is_unavailable() {
            let probe = Ok(service_info("0.2.1", ""));
            assert_eq!(
                WifiCommissioningServiceClient::availability(probe).0,
                unavailable(Some(version("0.2.1", false)))
            );
        }

        #[test]
        fn mismatch_is_checked_before_the_interface() {
            let probe = Ok(service_info("0.1.9", ""));
            assert_eq!(
                WifiCommissioningServiceClient::availability(probe).0,
                unavailable(Some(version("0.1.9", true)))
            );
        }

        #[test]
        fn matching_version_with_interface_is_available() {
            for current in ["0.2.1", "1.0.0"] {
                let probe = Ok(service_info(current, "wlan0"));
                assert_eq!(
                    WifiCommissioningServiceClient::availability(probe).0,
                    WifiAvailability::Available {
                        version: current.to_string(),
                        interface_name: "wlan0".to_string(),
                    }
                );
            }
        }
    }

    mod request_timeout {
        use super::*;
        use crate::http_client::{handle_service_result, is_timeout, silent_socket};
        use actix_web::{body::to_bytes, http::StatusCode};
        use tempfile::TempDir;

        const SHORT: Duration = Duration::from_millis(100);
        // ends a test whose request does not use the client timeout
        const TEST_GUARD: Duration = Duration::from_secs(5);
        const TIMEOUT_ERROR: &str = "wifi-commissioning-service did not answer within 0 s";

        /// Client for a wifi-commissioning-service that accepts connections and never answers
        fn silent_wcs() -> (TempDir, WifiCommissioningServiceClient) {
            let (dir, path) = silent_socket::bind();
            let client = WifiCommissioningServiceClient {
                client: unix_socket_client(path.to_str().expect("invalid socket path"))
                    .expect("failed to create client"),
                timeout: SHORT,
            };
            (dir, client)
        }

        async fn expect_timeout<T: Debug>(request: impl Future<Output = Result<T>>) {
            let e = tokio::time::timeout(TEST_GUARD, request)
                .await
                .expect("request did not use the client timeout")
                .expect_err("request to a silent wifi-commissioning-service must fail");
            assert!(is_timeout(&e), "expected a timeout, got: {e:#}");
            assert_eq!(e.to_string(), TIMEOUT_ERROR);
        }

        #[tokio::test]
        async fn all_requests_time_out() {
            let (_dir, client) = silent_wcs();
            expect_timeout(client.scan()).await;
            expect_timeout(client.scan_results()).await;
            expect_timeout(client.connect(WifiConnectRequest {
                ssid: "MyNetwork".to_string(),
                psk: "a".repeat(64),
            }))
            .await;
            expect_timeout(client.disconnect()).await;
            expect_timeout(client.status()).await;
            expect_timeout(client.saved_networks()).await;
            expect_timeout(client.forget_network(WifiForgetRequest {
                ssid: "OldNetwork".to_string(),
            }))
            .await;
            expect_timeout(client.service_info()).await;
        }

        #[tokio::test]
        async fn availability_check_ends_unavailable() {
            let (_dir, client) = silent_wcs();
            let (availability, _) = tokio::time::timeout(TEST_GUARD, client.check_availability())
                .await
                .expect("availability check did not use the client timeout");
            assert_eq!(
                availability,
                WifiAvailability::Unavailable {
                    socket_present: true,
                    version_info: None,
                }
            );
        }

        #[tokio::test]
        async fn timeout_is_answered_with_gateway_timeout() {
            let (_dir, client) = silent_wcs();
            let result = tokio::time::timeout(TEST_GUARD, client.disconnect())
                .await
                .expect("request did not use the client timeout");
            let res = handle_service_result(result.map(|_| ()), "wifi_disconnect");

            assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
            let body = to_bytes(res.into_body())
                .await
                .expect("failed to read body");
            assert_eq!(body, TIMEOUT_ERROR.as_bytes());
        }
    }

    mod service_info_response {
        use super::*;

        #[test]
        fn deserializes_service_payload() {
            let json =
                r#"{"status":"ok","ble_enabled":true,"interface_name":"wlan0","version":"0.2.1"}"#;
            let resp: WifiServiceInfoResponse = serde_json::from_str(json).unwrap();
            assert_eq!(resp.interface_name, "wlan0");
            assert_eq!(resp.version, "0.2.1");
        }
    }

    mod service_state {
        use super::*;
        use omnect_ui_core::types::VersionInfo;

        fn unavailable(
            socket_present: bool,
            version_info: Option<VersionInfo>,
        ) -> WifiAvailability {
            WifiAvailability::Unavailable {
                socket_present,
                version_info,
            }
        }

        fn mismatch() -> VersionInfo {
            VersionInfo {
                required: ">=0.2.1".to_string(),
                current: "0.2.0".to_string(),
                mismatch: true,
            }
        }

        #[test]
        fn missing_socket_and_failed_probe_are_retried() {
            assert!(is_retryable(&unavailable(false, None)));
            assert!(is_retryable(&unavailable(true, None)));
        }

        #[test]
        fn known_version_and_available_are_final() {
            assert!(!is_retryable(&unavailable(true, Some(mismatch()))));
            assert!(!is_retryable(&WifiAvailability::Available {
                version: "0.2.1".to_string(),
                interface_name: "wlan0".to_string(),
            }));
        }

        #[test]
        fn probes_first_time_and_after_interval() {
            let now = Instant::now();
            let retryable = unavailable(true, None);
            assert!(needs_probe(&retryable, None, now));
            assert!(!needs_probe(
                &retryable,
                Some(now),
                now + PROBE_INTERVAL / 2
            ));
            assert!(needs_probe(&retryable, Some(now), now + PROBE_INTERVAL));
        }

        #[test]
        fn never_probes_a_final_state() {
            assert!(!needs_probe(
                &unavailable(true, Some(mismatch())),
                None,
                Instant::now()
            ));
        }

        #[tokio::test]
        async fn missing_socket_is_probed_again_after_interval() {
            let service = WifiService::new(PathBuf::from("/tmp/nonexistent-wifi.sock"));
            assert_eq!(service.availability().await, unavailable(false, None));
            assert!(service.client().await.is_none());

            let mut state = service.state.lock().await;
            let first = state.last_probe.expect("probe time is set");
            state.last_probe = first.checked_sub(PROBE_INTERVAL);
            drop(state);

            let _ = service.availability().await;
            assert!(service.state.lock().await.last_probe.unwrap() >= first);
        }
    }
}
