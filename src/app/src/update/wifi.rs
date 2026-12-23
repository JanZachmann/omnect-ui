use std::collections::HashMap;

use crux_core::{Command, render::render};

use crate::{
    Effect, TimeCmd, auth_get, auth_post, build_url,
    events::{Event, WifiEvent},
    http_get,
    model::Model,
    types::{
        WifiAvailability, WifiConnectionState, WifiConnectionStatus, WifiNetwork,
        WifiSavedNetworksResponse, WifiScanResultsResponse, WifiScanState, WifiState,
        WifiStatusResponse,
    },
    wifi_psk,
};

/// Max scan poll attempts (500ms each → 30s total)
const SCAN_POLL_MAX_ATTEMPTS: u32 = 60;
/// Max connect poll attempts (1s each → 45s total). wcs gives up after 30 s for the
/// association and 6 s for the IP address, and before that it may wait on its previous connect.
const CONNECT_POLL_MAX_ATTEMPTS: u32 = 45;
/// `WiFi` scan poll interval
const WIFI_SCAN_POLL_INTERVAL_MS: u64 = 500;
/// `WiFi` connect poll interval
const WIFI_CONNECT_POLL_INTERVAL_MS: u64 = 1000;
/// First delay before the availability is checked again; it doubles on each retry
const WIFI_AVAILABILITY_RETRY_MIN_MS: u64 = 5_000;
/// Longest delay between two availability checks
const WIFI_AVAILABILITY_RETRY_MAX_MS: u64 = 60_000;

/// Helper to get mutable reference to the Ready variant fields
macro_rules! with_ready_state {
    ($model:expr, |$iface:ident, $status:ident, $scan_state:ident, $scan_results:ident, $saved:ident, $scan_poll:ident, $connect_poll:ident| $body:block) => {
        if let WifiState::Ready {
            interface_name: $iface,
            status: $status,
            scan_state: $scan_state,
            scan_results: $scan_results,
            saved_networks: $saved,
            scan_poll_attempt: $scan_poll,
            connect_poll_attempt: $connect_poll,
            ..
        } = &mut $model.wifi_state
        {
            $body
        } else {
            log::warn!("WiFi event received but state is Unavailable");
            Command::done()
        }
    };
}

pub fn handle(event: WifiEvent, model: &mut Model) -> Command<Effect, Event> {
    match event {
        WifiEvent::CheckAvailability => {
            // Silent background check fired on init — must not drive the global
            // loading spinner (CheckAvailabilityResponse never clears it).
            http_get!(
                Wifi,
                WifiEvent,
                build_url("/wifi/available"),
                CheckAvailabilityResponse,
                WifiAvailability
            )
        }

        WifiEvent::CheckAvailabilityResponse(result) => match result {
            Ok(WifiAvailability::Available {
                interface_name,
                version,
            }) => {
                model.wifi_availability_retries = 0;
                model.wifi_state = WifiState::Ready {
                    interface_name,
                    version: Some(version),
                    status: WifiConnectionStatus::default(),
                    status_error: None,
                    scan_state: WifiScanState::Idle,
                    scan_results: Vec::new(),
                    saved_networks: Vec::new(),
                    saved_networks_error: None,
                    scan_poll_attempt: 0,
                    connect_poll_attempt: 0,
                };
                // Only fetch status and saved networks if authenticated
                if model.is_authenticated {
                    Command::all([
                        render(),
                        handle(WifiEvent::GetStatus, model),
                        handle(WifiEvent::GetSavedNetworks, model),
                    ])
                } else {
                    render()
                }
            }
            Ok(WifiAvailability::Unavailable {
                socket_present,
                version_info,
            }) => {
                // Without a version the service may still be starting: check again.
                // A known version (mismatch or no interface) does not change until a restart.
                let retry = version_info.is_none();
                model.wifi_state = WifiState::Unavailable {
                    socket_present,
                    version_info,
                };
                if retry {
                    Command::all([render(), schedule_availability_retry(model)])
                } else {
                    model.wifi_availability_retries = 0;
                    render()
                }
            }
            Err(e) => {
                log::error!("WiFi availability check failed: {e}");
                model.wifi_state = WifiState::Unavailable {
                    socket_present: false,
                    version_info: None,
                };
                Command::all([render(), schedule_availability_retry(model)])
            }
        },

        WifiEvent::Scan => {
            with_ready_state!(model, |_iface,
                                      _status,
                                      scan_state,
                                      _scan_results,
                                      _saved,
                                      scan_poll,
                                      _connect_poll| {
                *scan_state = WifiScanState::Scanning;
                *scan_poll = 0;
                auth_post!(
                    Wifi,
                    WifiEvent,
                    model,
                    "/wifi/scan",
                    ScanResponse,
                    "WiFi scan"
                )
            })
        }

        WifiEvent::ScanResponse(result) => {
            model.stop_loading();
            if let Err(e) = result {
                with_ready_state!(
                    model,
                    |_iface,
                     _status,
                     scan_state,
                     _scan_results,
                     _saved,
                     _scan_poll,
                     _connect_poll| {
                        *scan_state = WifiScanState::Error(e);
                        render()
                    }
                )
            } else {
                // Scan accepted; schedule first poll tick
                Command::all([render(), schedule_scan_poll()])
            }
        }

        WifiEvent::ScanPollTick => {
            with_ready_state!(model, |_iface,
                                      _status,
                                      scan_state,
                                      _scan_results,
                                      _saved,
                                      scan_poll,
                                      _connect_poll| {
                if !matches!(scan_state, WifiScanState::Scanning) {
                    return Command::done();
                }
                if *scan_poll >= SCAN_POLL_MAX_ATTEMPTS {
                    *scan_state = WifiScanState::Error("Scan timed out".to_string());
                    return render();
                }
                *scan_poll += 1;
                // Without a session the poll waits for the next login, up to its attempt limit
                if model.auth_token.is_none() {
                    return schedule_scan_poll();
                }
                Command::all([
                    auth_get!(
                        Wifi, WifiEvent, model,
                        "/wifi/scan/results",
                        ScanResultsResponse, "WiFi scan results",
                        expect_json: WifiScanResultsResponse
                    ),
                    schedule_scan_poll(),
                ])
            })
        }

        WifiEvent::ScanResultsResponse(result) => match result {
            Ok(response) => {
                with_ready_state!(
                    model,
                    |_iface,
                     _status,
                     scan_state,
                     scan_results,
                     _saved,
                     _scan_poll,
                     _connect_poll| {
                        if response.state == "finished" {
                            // Deduplicate by SSID, keeping strongest signal per SSID
                            let mut best: HashMap<String, WifiNetwork> = HashMap::new();
                            for net in response.networks {
                                let entry =
                                    best.entry(net.ssid.clone()).or_insert_with(|| WifiNetwork {
                                        ssid: net.ssid.clone(),
                                        mac: net.mac.clone(),
                                        ch: net.ch,
                                        rssi: net.rssi,
                                    });
                                if net.rssi > entry.rssi {
                                    *entry = net;
                                }
                            }
                            // Sort by RSSI descending (strongest first)
                            let mut networks: Vec<WifiNetwork> = best.into_values().collect();
                            networks.sort_by_key(|n| std::cmp::Reverse(n.rssi));

                            *scan_results = networks;
                            *scan_state = WifiScanState::Finished;
                        }
                        // If state is still "scanning", the next poll tick asks again
                        render()
                    }
                )
            }
            Err(e) => {
                with_ready_state!(
                    model,
                    |_iface,
                     _status,
                     scan_state,
                     _scan_results,
                     _saved,
                     _scan_poll,
                     _connect_poll| {
                        *scan_state = WifiScanState::Error(e);
                        render()
                    }
                )
            }
        },

        WifiEvent::Connect { ssid, password } => {
            // Input validation
            if ssid.trim().is_empty() {
                return with_ready_state!(
                    model,
                    |_iface,
                     _status,
                     _scan_state,
                     _scan_results,
                     _saved,
                     _scan_poll,
                     _connect_poll| {
                        _status.state =
                            WifiConnectionState::Failed("SSID cannot be empty".to_string());
                        render()
                    }
                );
            }
            if password.is_empty() {
                return with_ready_state!(
                    model,
                    |_iface,
                     _status,
                     _scan_state,
                     _scan_results,
                     _saved,
                     _scan_poll,
                     _connect_poll| {
                        _status.state =
                            WifiConnectionState::Failed("Password cannot be empty".to_string());
                        render()
                    }
                );
            }

            // Compute WPA PSK
            let psk = wifi_psk::compute_wpa_psk(&password, &ssid);
            // A status request sent before the connect may report the previous network
            model.wifi_status_applied_id = model.wifi_status_request_id;
            model.wifi_connect_accepted_request_id = None;

            with_ready_state!(model, |_iface,
                                      status,
                                      _scan_state,
                                      _scan_results,
                                      _saved,
                                      _scan_poll,
                                      connect_poll| {
                status.state = WifiConnectionState::Connecting;
                *connect_poll = 0;

                auth_post!(
                    Wifi, WifiEvent, model,
                    "/wifi/connect",
                    ConnectResponse, "WiFi connect",
                    body_json: &serde_json::json!({ "ssid": ssid, "psk": psk })
                )
            })
        }

        WifiEvent::ConnectResponse(result) => {
            model.stop_loading();
            if let Err(e) = result {
                with_ready_state!(
                    model,
                    |_iface,
                     status,
                     _scan_state,
                     _scan_results,
                     _saved,
                     _scan_poll,
                     _connect_poll| {
                        status.state = WifiConnectionState::Failed(e);
                        render()
                    }
                )
            } else {
                model.wifi_connect_accepted_request_id = Some(model.wifi_status_request_id);
                Command::all([render(), start_connect_poll(model)])
            }
        }

        WifiEvent::ConnectPollTick(poll_id) => {
            let WifiState::Ready {
                status,
                connect_poll_attempt,
                ..
            } = &mut model.wifi_state
            else {
                return Command::done();
            };
            // A newer poll replaced this one
            if poll_id != model.wifi_connect_poll_id
                || !matches!(status.state, WifiConnectionState::Connecting)
            {
                return Command::done();
            }
            if *connect_poll_attempt >= CONNECT_POLL_MAX_ATTEMPTS {
                status.state = WifiConnectionState::Failed("Connection timed out".to_string());
                model.wifi_connect_timeout_request_id = model.wifi_status_request_id;
                return render();
            }
            *connect_poll_attempt += 1;
            // Without a session the poll waits for the next login, up to its attempt limit
            if model.auth_token.is_none() {
                return schedule_connect_poll(poll_id);
            }
            Command::all([
                get_status(model, "WiFi connect status"),
                schedule_connect_poll(poll_id),
            ])
        }

        WifiEvent::StatusResponse(id, _) if id <= model.wifi_status_applied_id => {
            log::debug!("dropped WiFi status response {id}: a newer one was applied");
            Command::done()
        }

        // Only a good answer counts as applied, so an older good answer that comes after a
        // failed one still shows the status.
        WifiEvent::StatusResponse(id, result) => match result {
            Ok(response) => {
                model.wifi_status_applied_id = id;
                if let WifiState::Ready { status_error, .. } = &mut model.wifi_state {
                    *status_error = None;
                }
                let connect_ended = model
                    .wifi_connect_accepted_request_id
                    .is_some_and(|accepted| id > accepted);
                with_ready_state!(
                    model,
                    |_iface,
                     status,
                     _scan_state,
                     _scan_results,
                     _saved,
                     _scan_poll,
                     connect_poll| {
                        let was_connecting =
                            matches!(status.state, WifiConnectionState::Connecting);

                        status.ssid = response.ssid;
                        status.ip_address = response.ip_address;

                        match response.state.as_str() {
                            "connected" => {
                                status.state = WifiConnectionState::Connected;
                                if was_connecting {
                                    // Auto-refresh saved networks after successful connect
                                    return Command::all([
                                        render(),
                                        handle(WifiEvent::GetSavedNetworks, model),
                                    ]);
                                }
                            }
                            "failed" if was_connecting => {
                                status.state =
                                    WifiConnectionState::Failed("Connection failed".to_string());
                            }
                            // wcs reports connecting before it accepts a connect, so an idle answer
                            // to a request sent after that means a disconnect ran in the meantime.
                            "idle" if !was_connecting || connect_ended => {
                                status.state = WifiConnectionState::Idle;
                            }
                            // A connect runs that this page did not start, e.g. before a reload.
                            // A request sent before a poll timeout does not start the poll again.
                            "connecting"
                                if !was_connecting
                                    && id > model.wifi_connect_timeout_request_id =>
                            {
                                status.state = WifiConnectionState::Connecting;
                                *connect_poll = 0;
                                model.wifi_connect_accepted_request_id =
                                    Some(model.wifi_status_request_id);
                                return Command::all([render(), start_connect_poll(model)]);
                            }
                            _ => {}
                        }
                        render()
                    }
                )
            }
            // The connection state stays as it is, so a connect poll goes on until its timeout.
            Err(e) => {
                log::error!("WiFi status poll failed: {e}");
                if let WifiState::Ready { status_error, .. } = &mut model.wifi_state {
                    *status_error = Some(e);
                    render()
                } else {
                    Command::done()
                }
            }
        },

        WifiEvent::Disconnect => {
            auth_post!(
                Wifi,
                WifiEvent,
                model,
                "/wifi/disconnect",
                DisconnectResponse,
                "WiFi disconnect"
            )
        }

        WifiEvent::DisconnectResponse(result) => {
            model.stop_loading();
            if let Err(e) = result {
                with_ready_state!(
                    model,
                    |_iface,
                     status,
                     _scan_state,
                     _scan_results,
                     _saved,
                     _scan_poll,
                     _connect_poll| {
                        status.state = WifiConnectionState::Failed(e);
                        render()
                    }
                )
            } else {
                // Refresh status after disconnect
                handle(WifiEvent::GetStatus, model)
            }
        }

        WifiEvent::GetStatus => get_status(model, "WiFi status"),

        WifiEvent::GetSavedNetworks => {
            auth_get!(
                Wifi, WifiEvent, model,
                "/wifi/networks",
                SavedNetworksResponse, "WiFi networks",
                expect_json: WifiSavedNetworksResponse
            )
        }

        WifiEvent::SavedNetworksResponse(result) => {
            if let WifiState::Ready {
                saved_networks,
                saved_networks_error,
                ..
            } = &mut model.wifi_state
            {
                match result {
                    Ok(response) => {
                        *saved_networks = response.networks;
                        *saved_networks_error = None;
                    }
                    Err(e) => *saved_networks_error = Some(e),
                }
                render()
            } else {
                Command::done()
            }
        }

        WifiEvent::ForgetNetwork { ssid } => {
            auth_post!(
                Wifi, WifiEvent, model,
                "/wifi/networks/forget",
                ForgetNetworkResponse, "WiFi forget network",
                body_json: &serde_json::json!({ "ssid": ssid })
            )
        }

        WifiEvent::ForgetNetworkResponse(result) => {
            model.stop_loading();
            if let Err(e) = result {
                model.set_error_and_render(e)
            } else {
                // Auto-refresh saved networks and status after forget
                Command::all([
                    render(),
                    handle(WifiEvent::GetSavedNetworks, model),
                    handle(WifiEvent::GetStatus, model),
                ])
            }
        }
    }
}

fn availability_retry_delay_ms(retries: u32) -> u64 {
    WIFI_AVAILABILITY_RETRY_MIN_MS
        .saturating_mul(1_u64 << retries.min(16))
        .min(WIFI_AVAILABILITY_RETRY_MAX_MS)
}

fn schedule_availability_retry(model: &mut Model) -> Command<Effect, Event> {
    let delay_ms = availability_retry_delay_ms(model.wifi_availability_retries);
    model.wifi_availability_retries = model.wifi_availability_retries.saturating_add(1);
    let (timer, handle) = TimeCmd::notify_after(std::time::Duration::from_millis(delay_ms));
    std::mem::forget(handle);
    timer.then_send(|_| Event::Wifi(WifiEvent::CheckAvailability))
}

fn schedule_scan_poll() -> Command<Effect, Event> {
    let (timer, handle) =
        TimeCmd::notify_after(std::time::Duration::from_millis(WIFI_SCAN_POLL_INTERVAL_MS));
    std::mem::forget(handle);
    timer.then_send(|_| Event::Wifi(WifiEvent::ScanPollTick))
}

fn get_status(model: &mut Model, action: &'static str) -> Command<Effect, Event> {
    model.wifi_status_request_id += 1;
    let id = model.wifi_status_request_id;
    auth_get!(
        Wifi, WifiEvent, model,
        "/wifi/status",
        StatusResponse, action,
        id: id,
        expect_json: WifiStatusResponse
    )
}

/// Starts a connect poll. A poll that is still running ends at its next tick.
fn start_connect_poll(model: &mut Model) -> Command<Effect, Event> {
    model.wifi_connect_poll_id += 1;
    schedule_connect_poll(model.wifi_connect_poll_id)
}

fn schedule_connect_poll(poll_id: u64) -> Command<Effect, Event> {
    let (timer, handle) = TimeCmd::notify_after(std::time::Duration::from_millis(
        WIFI_CONNECT_POLL_INTERVAL_MS,
    ));
    std::mem::forget(handle);
    timer.then_send(move |_| Event::Wifi(WifiEvent::ConnectPollTick(poll_id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EffectTestExt,
        types::{VersionInfo, WifiAvailability, WifiSavedNetwork},
    };

    fn model_with_ready_state() -> Model {
        Model {
            auth_token: Some("test-token".to_string()),
            is_authenticated: true,
            wifi_state: WifiState::Ready {
                interface_name: "wlan0".to_string(),
                version: Some("0.1.0".to_string()),
                status: WifiConnectionStatus::default(),
                status_error: None,
                scan_state: WifiScanState::Idle,
                scan_results: Vec::new(),
                saved_networks: Vec::new(),
                saved_networks_error: None,
                scan_poll_attempt: 0,
                connect_poll_attempt: 0,
            },
            ..Default::default()
        }
    }

    fn has_http(cmd: &mut Command<Effect, Event>) -> bool {
        cmd.effects().any(|e| matches!(e, Effect::Http(_)))
    }

    fn has_timer(cmd: &mut Command<Effect, Event>) -> bool {
        cmd.effects().any(|e| matches!(e, Effect::Time(_)))
    }

    mod check_availability {
        use super::*;

        #[test]
        fn sends_get_to_availability_endpoint() {
            let mut model = Model::default();
            let mut cmd = handle(WifiEvent::CheckAvailability, &mut model);

            // Silent http_get! produces a single Http effect (no loading, no render).
            cmd.expect_only_http_with(|op| {
                assert_eq!(op.url, "https://relative/wifi/available");
                assert_eq!(op.method, "GET");
            });
            // The silent check must not set the global loading flag.
            assert!(!model.is_loading);
        }

        #[test]
        fn check_availability_success_transitions_to_ready() {
            let mut model = Model::default();
            let result = Ok(WifiAvailability::Available {
                version: "0.1.0".to_string(),
                interface_name: "wlan0".to_string(),
            });
            let _ = handle(WifiEvent::CheckAvailabilityResponse(result), &mut model);

            match &model.wifi_state {
                WifiState::Ready { interface_name, .. } => {
                    assert_eq!(interface_name, "wlan0");
                }
                _ => panic!("Expected Ready state"),
            }
        }

        #[test]
        fn check_availability_unavailable_response() {
            let mut model = Model::default();
            let version_info = VersionInfo {
                required: ">=0.2.1".to_string(),
                current: "0.2.0".to_string(),
                mismatch: true,
            };
            let result = Ok(WifiAvailability::Unavailable {
                socket_present: true,
                version_info: Some(version_info.clone()),
            });
            let _ = handle(WifiEvent::CheckAvailabilityResponse(result), &mut model);
            assert_eq!(
                model.wifi_state,
                WifiState::Unavailable {
                    socket_present: true,
                    version_info: Some(version_info),
                }
            );
        }

        #[test]
        fn unreachable_service_reports_no_version_info() {
            let mut model = Model::default();
            let result = Ok(WifiAvailability::Unavailable {
                socket_present: true,
                version_info: None,
            });
            let _ = handle(WifiEvent::CheckAvailabilityResponse(result), &mut model);
            assert_eq!(
                model.wifi_state,
                WifiState::Unavailable {
                    socket_present: true,
                    version_info: None,
                }
            );
        }

        #[test]
        fn error_response_stays_unavailable() {
            let mut model = Model::default();
            let result = Err("network error".to_string());
            let _ = handle(WifiEvent::CheckAvailabilityResponse(result), &mut model);
            assert_eq!(
                model.wifi_state,
                WifiState::Unavailable {
                    socket_present: false,
                    version_info: None,
                }
            );
        }
    }

    mod availability_retry {
        use super::*;
        use crux_time::protocol::{Duration as TimeDuration, TimeRequest, TimeResponse};

        fn unavailable(version_info: Option<VersionInfo>) -> WifiAvailability {
            WifiAvailability::Unavailable {
                socket_present: true,
                version_info,
            }
        }

        /// The delay of the retry timer, if the command schedules one.
        fn retry_delay(cmd: &mut Command<Effect, Event>) -> Option<TimeDuration> {
            cmd.effects().find_map(|e| match e {
                Effect::Time(_) => match e.expect_time().split().0 {
                    TimeRequest::NotifyAfter { duration, .. } => Some(duration),
                    _ => None,
                },
                _ => None,
            })
        }

        #[test]
        fn retries_with_growing_delay_while_service_gives_no_version() {
            let mut model = Model::default();
            for expected_ms in [5_000, 10_000, 20_000, 40_000, 60_000, 60_000] {
                let mut cmd = handle(
                    WifiEvent::CheckAvailabilityResponse(Ok(unavailable(None))),
                    &mut model,
                );
                assert_eq!(
                    retry_delay(&mut cmd),
                    Some(TimeDuration::from_millis(expected_ms))
                );
            }
        }

        #[test]
        fn retries_after_request_error() {
            let mut model = Model::default();
            let mut cmd = handle(
                WifiEvent::CheckAvailabilityResponse(Err("network error".to_string())),
                &mut model,
            );
            assert_eq!(
                retry_delay(&mut cmd),
                Some(TimeDuration::from_millis(5_000))
            );
        }

        #[test]
        fn no_retry_after_version_mismatch() {
            let mut model = Model {
                wifi_availability_retries: 3,
                ..Default::default()
            };
            let version_info = VersionInfo {
                required: ">=0.2.1".to_string(),
                current: "0.2.0".to_string(),
                mismatch: true,
            };
            let mut cmd = handle(
                WifiEvent::CheckAvailabilityResponse(Ok(unavailable(Some(version_info)))),
                &mut model,
            );
            assert_eq!(retry_delay(&mut cmd), None);
            assert_eq!(model.wifi_availability_retries, 0);
        }

        #[test]
        fn no_retry_once_available() {
            let mut model = Model {
                wifi_availability_retries: 3,
                ..Default::default()
            };
            let mut cmd = handle(
                WifiEvent::CheckAvailabilityResponse(Ok(WifiAvailability::Available {
                    version: "0.2.1".to_string(),
                    interface_name: "wlan0".to_string(),
                })),
                &mut model,
            );
            assert_eq!(retry_delay(&mut cmd), None);
            assert_eq!(model.wifi_availability_retries, 0);
        }

        #[test]
        fn timer_sends_silent_availability_check() {
            let mut model = Model::default();
            let mut cmd = handle(
                WifiEvent::CheckAvailabilityResponse(Ok(unavailable(None))),
                &mut model,
            );
            let mut timer = cmd
                .effects()
                .find_map(|e| match e {
                    Effect::Time(_) => Some(e.expect_time()),
                    _ => None,
                })
                .expect("retry timer");
            let TimeRequest::NotifyAfter { id, .. } = timer.operation else {
                panic!("expected NotifyAfter");
            };
            timer
                .resolve(TimeResponse::DurationElapsed { id })
                .expect("resolve timer");

            let event = cmd.events().next().expect("event after timer");
            let Event::Wifi(wifi_event) = event else {
                panic!("expected WiFi event");
            };
            assert!(matches!(wifi_event, WifiEvent::CheckAvailability));

            let mut check = handle(wifi_event, &mut model);
            check.expect_only_http_with(|op| {
                assert_eq!(op.url, "https://relative/wifi/available");
            });
            assert!(!model.is_loading);
        }
    }

    mod scan {
        use super::*;

        #[test]
        fn scan_sets_scanning_state() {
            let mut model = model_with_ready_state();
            let _ = handle(WifiEvent::Scan, &mut model);

            if let WifiState::Ready {
                scan_state,
                scan_poll_attempt,
                ..
            } = &model.wifi_state
            {
                assert_eq!(*scan_state, WifiScanState::Scanning);
                assert_eq!(*scan_poll_attempt, 0);
            } else {
                panic!("Expected Ready state");
            }
        }

        #[test]
        fn scan_error_sets_error_state() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::ScanResponse(Err("scan failed".to_string())),
                &mut model,
            );

            if let WifiState::Ready { scan_state, .. } = &model.wifi_state {
                assert_eq!(*scan_state, WifiScanState::Error("scan failed".to_string()));
            }
        }

        #[test]
        fn scan_response_clears_loading() {
            for result in [Ok(()), Err("scan failed".to_string())] {
                let mut model = model_with_ready_state();
                model.start_loading();
                let _ = handle(WifiEvent::ScanResponse(result), &mut model);
                assert!(!model.is_loading);
            }
        }

        #[test]
        fn scan_poll_increments_attempt() {
            let mut model = model_with_ready_state();
            // Set scanning state
            if let WifiState::Ready { scan_state, .. } = &mut model.wifi_state {
                *scan_state = WifiScanState::Scanning;
            }
            let _ = handle(WifiEvent::ScanPollTick, &mut model);

            if let WifiState::Ready {
                scan_poll_attempt, ..
            } = &model.wifi_state
            {
                assert_eq!(*scan_poll_attempt, 1);
            }
        }

        #[test]
        fn scan_poll_without_session_waits_silently() {
            let mut model = model_with_ready_state();
            model.invalidate_session();
            model.start_loading();
            model.error_message = Some("user error".to_string());
            if let WifiState::Ready { scan_state, .. } = &mut model.wifi_state {
                *scan_state = WifiScanState::Scanning;
            }

            let mut cmd = handle(WifiEvent::ScanPollTick, &mut model);

            assert!(!has_http(&mut cmd));
            assert!(model.is_loading);
            assert_eq!(model.error_message.as_deref(), Some("user error"));
            assert!(model.background_error_message.is_none());
            assert!(matches!(
                model.wifi_state,
                WifiState::Ready {
                    scan_state: WifiScanState::Scanning,
                    scan_poll_attempt: 1,
                    ..
                }
            ));
        }

        #[test]
        fn scan_poll_stops_after_its_own_401() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { scan_state, .. } = &mut model.wifi_state {
                *scan_state = WifiScanState::Scanning;
            }

            let _ = crate::update::update(
                Event::Auth(crate::events::AuthEvent::Unauthorized(Box::new(
                    Event::Wifi(WifiEvent::ScanResultsResponse(Err(
                        crate::SESSION_EXPIRED_MESSAGE.into(),
                    ))),
                ))),
                &mut model,
            );
            let mut cmd = handle(WifiEvent::ScanPollTick, &mut model);

            cmd.expect_done();
            assert!(model.background_error_message.is_none());
        }

        #[test]
        fn connect_poll_goes_on_after_the_next_login() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { status, .. } = &mut model.wifi_state {
                status.state = WifiConnectionState::Connecting;
            }

            let _ = crate::update::update(
                Event::Auth(crate::events::AuthEvent::Unauthorized(Box::new(
                    Event::Wifi(WifiEvent::StatusResponse(
                        1,
                        Err(crate::SESSION_EXPIRED_MESSAGE.into()),
                    )),
                ))),
                &mut model,
            );
            let mut cmd = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            assert!(!has_http(&mut cmd));
            assert!(model.background_error_message.is_none());

            model.auth_token = Some("new-token".to_string());
            let mut cmd = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            assert!(has_http(&mut cmd));
        }

        #[test]
        fn scan_poll_timeout() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready {
                scan_state,
                scan_poll_attempt,
                ..
            } = &mut model.wifi_state
            {
                *scan_state = WifiScanState::Scanning;
                *scan_poll_attempt = SCAN_POLL_MAX_ATTEMPTS;
            }
            let _ = handle(WifiEvent::ScanPollTick, &mut model);

            if let WifiState::Ready { scan_state, .. } = &model.wifi_state {
                assert!(
                    matches!(scan_state, WifiScanState::Error(msg) if msg.contains("timed out"))
                );
            }
        }

        #[test]
        fn scan_results_deduplicate_by_ssid() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { scan_state, .. } = &mut model.wifi_state {
                *scan_state = WifiScanState::Scanning;
            }
            let response = WifiScanResultsResponse {
                status: "ok".to_string(),
                state: "finished".to_string(),
                networks: vec![
                    WifiNetwork {
                        ssid: "MyNet".to_string(),
                        mac: "aa:bb:cc:dd:ee:ff".to_string(),
                        ch: 6,
                        rssi: -70,
                    },
                    WifiNetwork {
                        ssid: "MyNet".to_string(),
                        mac: "11:22:33:44:55:66".to_string(),
                        ch: 11,
                        rssi: -50,
                    },
                    WifiNetwork {
                        ssid: "Other".to_string(),
                        mac: "ff:ff:ff:ff:ff:ff".to_string(),
                        ch: 1,
                        rssi: -80,
                    },
                ],
            };
            let _ = handle(WifiEvent::ScanResultsResponse(Ok(response)), &mut model);

            if let WifiState::Ready {
                scan_state,
                scan_results,
                ..
            } = &model.wifi_state
            {
                assert_eq!(*scan_state, WifiScanState::Finished);
                assert_eq!(scan_results.len(), 2);
                // Strongest first
                assert_eq!(scan_results[0].ssid, "MyNet");
                assert_eq!(scan_results[0].rssi, -50);
                assert_eq!(scan_results[1].ssid, "Other");
            }
        }

        #[test]
        fn scan_results_while_still_scanning_keeps_state() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { scan_state, .. } = &mut model.wifi_state {
                *scan_state = WifiScanState::Scanning;
            }
            let response = WifiScanResultsResponse {
                status: "ok".to_string(),
                state: "scanning".to_string(),
                networks: vec![],
            };
            let _ = handle(WifiEvent::ScanResultsResponse(Ok(response)), &mut model);

            if let WifiState::Ready { scan_state, .. } = &model.wifi_state {
                assert_eq!(*scan_state, WifiScanState::Scanning);
            }
        }
    }

    mod connect {
        use super::*;

        #[test]
        fn empty_ssid_fails_validation() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "  ".to_string(),
                    password: "secret".to_string(),
                },
                &mut model,
            );

            if let WifiState::Ready { status, .. } = &model.wifi_state {
                assert!(matches!(
                    &status.state,
                    WifiConnectionState::Failed(msg) if msg.contains("SSID")
                ));
            }
        }

        #[test]
        fn empty_password_fails_validation() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "MyNet".to_string(),
                    password: String::new(),
                },
                &mut model,
            );

            if let WifiState::Ready { status, .. } = &model.wifi_state {
                assert!(matches!(
                    &status.state,
                    WifiConnectionState::Failed(msg) if msg.contains("Password")
                ));
            }
        }

        #[test]
        fn valid_connect_sets_connecting_state() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "MyNet".to_string(),
                    password: "password123".to_string(),
                },
                &mut model,
            );

            if let WifiState::Ready {
                status,
                connect_poll_attempt,
                ..
            } = &model.wifi_state
            {
                assert_eq!(status.state, WifiConnectionState::Connecting);
                assert_eq!(*connect_poll_attempt, 0);
            }
        }

        #[test]
        fn connect_error_sets_failed() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { status, .. } = &mut model.wifi_state {
                status.state = WifiConnectionState::Connecting;
            }
            let _ = handle(
                WifiEvent::ConnectResponse(Err("auth failed".to_string())),
                &mut model,
            );

            if let WifiState::Ready { status, .. } = &model.wifi_state {
                assert!(matches!(
                    &status.state,
                    WifiConnectionState::Failed(msg) if msg == "auth failed"
                ));
            }
        }

        #[test]
        fn connect_error_clears_loading() {
            let mut model = model_with_ready_state();
            model.start_loading();
            let _ = handle(
                WifiEvent::ConnectResponse(Err("auth failed".to_string())),
                &mut model,
            );
            assert!(!model.is_loading);
        }

        #[test]
        fn connect_poll_timeout() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready {
                status,
                connect_poll_attempt,
                ..
            } = &mut model.wifi_state
            {
                status.state = WifiConnectionState::Connecting;
                *connect_poll_attempt = CONNECT_POLL_MAX_ATTEMPTS;
            }
            let _ = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );

            if let WifiState::Ready { status, .. } = &model.wifi_state {
                assert!(matches!(
                    &status.state,
                    WifiConnectionState::Failed(msg) if msg.contains("timed out")
                ));
            }
        }

        #[test]
        fn status_connected_while_connecting_transitions() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { status, .. } = &mut model.wifi_state {
                status.state = WifiConnectionState::Connecting;
            }
            // Fixed lines in test constructors
            let response = WifiStatusResponse {
                status: "ok".to_string(),
                state: "connected".to_string(),
                ssid: Some("MyNet".to_string()),
                ip_address: Some("192.168.1.100".to_string()),
                interface_name: Some("wlan0".to_string()),
            };
            let _ = handle(WifiEvent::StatusResponse(1, Ok(response)), &mut model);

            if let WifiState::Ready { status, .. } = &model.wifi_state {
                assert_eq!(status.state, WifiConnectionState::Connected);
                assert_eq!(status.ssid.as_deref(), Some("MyNet"));
                assert_eq!(status.ip_address.as_deref(), Some("192.168.1.100"));
            }
        }

        #[test]
        fn status_failed_while_connecting_transitions() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { status, .. } = &mut model.wifi_state {
                status.state = WifiConnectionState::Connecting;
            }
            let response = WifiStatusResponse {
                status: "ok".to_string(),
                state: "failed".to_string(),
                ssid: None,
                ip_address: None,
                interface_name: None,
            };
            let _ = handle(WifiEvent::StatusResponse(1, Ok(response)), &mut model);

            if let WifiState::Ready { status, .. } = &model.wifi_state {
                assert!(matches!(
                    &status.state,
                    WifiConnectionState::Failed(msg) if msg.contains("failed")
                ));
            }
        }
    }

    mod status {
        use super::*;

        fn status_response(state: &str) -> WifiStatusResponse {
            WifiStatusResponse {
                status: "ok".to_string(),
                state: state.to_string(),
                ssid: None,
                ip_address: None,
                interface_name: None,
            }
        }

        fn status_error(model: &Model) -> Option<&str> {
            let WifiState::Ready { status_error, .. } = &model.wifi_state else {
                panic!("expected Ready state");
            };
            status_error.as_deref()
        }

        #[test]
        fn failed_status_request_sets_error_and_good_one_clears_it() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::StatusResponse(1, Err("WiFi status failed: 503".to_string())),
                &mut model,
            );
            assert_eq!(status_error(&model), Some("WiFi status failed: 503"));
            assert_eq!(model.error_message, None);

            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(status_error(&model), None);
        }

        #[test]
        fn failed_poll_while_connecting_keeps_connecting() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready { status, .. } = &mut model.wifi_state {
                status.state = WifiConnectionState::Connecting;
            }
            let _ = handle(
                WifiEvent::StatusResponse(1, Err("WiFi connect status failed: 503".to_string())),
                &mut model,
            );
            let WifiState::Ready { status, .. } = &model.wifi_state else {
                panic!("expected Ready state");
            };
            assert_eq!(status.state, WifiConnectionState::Connecting);
            assert_eq!(
                status_error(&model),
                Some("WiFi connect status failed: 503")
            );

            // polling goes on after the failed poll
            let mut cmd = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            cmd.expect_http_with(|op| {
                assert_eq!(op.url, "https://relative/wifi/status");
            });

            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("connecting"))),
                &mut model,
            );
            assert_eq!(status_error(&model), None);
        }

        fn connection_state(model: &Model) -> &WifiConnectionState {
            let WifiState::Ready { status, .. } = &model.wifi_state else {
                panic!("expected Ready state");
            };
            &status.state
        }

        fn connect_poll_attempt(model: &Model) -> u32 {
            let WifiState::Ready {
                connect_poll_attempt,
                ..
            } = &model.wifi_state
            else {
                panic!("expected Ready state");
            };
            *connect_poll_attempt
        }

        /// Starts a connect and sends two status polls, with the ids 1 and 2.
        fn connecting_with_two_polls() -> Model {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "MyNet".to_string(),
                    password: "secret123".to_string(),
                },
                &mut model,
            );
            let _ = handle(WifiEvent::ConnectResponse(Ok(())), &mut model);
            let _ = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            let _ = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            assert_eq!(model.wifi_status_request_id, 2);
            model
        }

        #[test]
        fn late_idle_after_connected_is_dropped() {
            let mut model = connecting_with_two_polls();
            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("connected"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Connected);

            let mut cmd = handle(
                WifiEvent::StatusResponse(1, Ok(status_response("idle"))),
                &mut model,
            );
            cmd.expect_done();
            assert_eq!(connection_state(&model), &WifiConnectionState::Connected);
        }

        #[test]
        fn late_error_after_good_answer_is_dropped() {
            let mut model = connecting_with_two_polls();
            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("connected"))),
                &mut model,
            );
            let _ = handle(
                WifiEvent::StatusResponse(1, Err("WiFi connect status failed: 503".to_string())),
                &mut model,
            );
            assert_eq!(status_error(&model), None);
            assert_eq!(connection_state(&model), &WifiConnectionState::Connected);
        }

        #[test]
        fn status_request_from_before_connect_is_dropped() {
            let mut model = model_with_ready_state();
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "MyNet".to_string(),
                    password: "secret123".to_string(),
                },
                &mut model,
            );
            let _ = handle(
                WifiEvent::StatusResponse(1, Ok(status_response("connected"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);
        }

        #[test]
        fn status_ids_go_on_after_wifi_gets_ready_again() {
            let mut model = model_with_ready_state();
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(
                WifiEvent::CheckAvailabilityResponse(Ok(WifiAvailability::Available {
                    version: "0.1.0".to_string(),
                    interface_name: "wlan0".to_string(),
                })),
                &mut model,
            );
            // the new Ready state sends a status request with the next id
            assert_eq!(model.wifi_status_request_id, 2);
            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("connected"))),
                &mut model,
            );
            let _ = handle(
                WifiEvent::StatusResponse(1, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Connected);
        }

        #[test]
        fn connecting_answer_shows_running_connect_and_polls() {
            let mut model = model_with_ready_state();
            if let WifiState::Ready {
                connect_poll_attempt,
                ..
            } = &mut model.wifi_state
            {
                *connect_poll_attempt = 30;
            }
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let mut cmd = handle(
                WifiEvent::StatusResponse(1, Ok(status_response("connecting"))),
                &mut model,
            );
            assert!(has_timer(&mut cmd));
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);
            assert_eq!(connect_poll_attempt(&model), 0);

            let mut cmd = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            cmd.expect_http_with(|op| {
                assert_eq!(op.url, "https://relative/wifi/status");
            });
        }

        fn timed_out(model: &mut Model) {
            if let WifiState::Ready {
                connect_poll_attempt,
                ..
            } = &mut model.wifi_state
            {
                *connect_poll_attempt = CONNECT_POLL_MAX_ATTEMPTS;
            }
            let _ = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                model,
            );
        }

        #[test]
        fn late_connecting_answer_after_timeout_starts_no_poll() {
            let mut model = connecting_with_two_polls();
            timed_out(&mut model);
            let mut cmd = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("connecting"))),
                &mut model,
            );
            assert!(!has_timer(&mut cmd));
            assert!(matches!(
                connection_state(&model),
                WifiConnectionState::Failed(msg) if msg.contains("timed out")
            ));

            // a request sent after the timeout shows the running connect again
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let mut cmd = handle(
                WifiEvent::StatusResponse(3, Ok(status_response("connecting"))),
                &mut model,
            );
            assert!(has_timer(&mut cmd));
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);
        }

        #[test]
        fn late_connected_answer_after_timeout_is_applied() {
            let mut model = connecting_with_two_polls();
            let _ = handle(
                WifiEvent::StatusResponse(1, Err("WiFi connect status failed: 503".to_string())),
                &mut model,
            );
            timed_out(&mut model);
            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("connected"))),
                &mut model,
            );
            assert_eq!(status_error(&model), None);
            assert_eq!(connection_state(&model), &WifiConnectionState::Connected);
        }

        #[test]
        fn older_good_answer_after_failed_one_is_applied() {
            let mut model = model_with_ready_state();
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(
                WifiEvent::StatusResponse(2, Err("WiFi status failed: 503".to_string())),
                &mut model,
            );
            assert_eq!(status_error(&model), Some("WiFi status failed: 503"));

            let _ = handle(
                WifiEvent::StatusResponse(1, Ok(status_response("connected"))),
                &mut model,
            );
            assert_eq!(status_error(&model), None);
            assert_eq!(connection_state(&model), &WifiConnectionState::Connected);
        }

        #[test]
        fn idle_answer_after_accepted_connect_ends_it() {
            let mut model = connecting_with_two_polls();
            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Idle);

            let mut cmd = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            cmd.expect_done();
        }

        #[test]
        fn idle_answer_to_request_before_accepted_connect_is_ignored() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "MyNet".to_string(),
                    password: "secret123".to_string(),
                },
                &mut model,
            );
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(
                WifiEvent::StatusResponse(1, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);

            // the answer can also come after the connect was accepted
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(WifiEvent::ConnectResponse(Ok(())), &mut model);
            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);
        }

        #[test]
        fn idle_answer_before_second_connect_is_accepted_is_ignored() {
            let mut model = connecting_with_two_polls();
            let old_poll = model.wifi_connect_poll_id;
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "Other".to_string(),
                    password: "secret123".to_string(),
                },
                &mut model,
            );
            // a tick of the running poll sends request 3 before wcs accepts the new connect
            let _ = handle(WifiEvent::ConnectPollTick(old_poll), &mut model);
            assert_eq!(model.wifi_status_request_id, 3);
            let _ = handle(
                WifiEvent::StatusResponse(3, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);
        }

        #[test]
        fn idle_answer_ends_connect_not_started_here() {
            let mut model = model_with_ready_state();
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(WifiEvent::GetStatus, &mut model);
            let _ = handle(
                WifiEvent::StatusResponse(1, Ok(status_response("connecting"))),
                &mut model,
            );
            // sent before the connecting answer came, so it may be older on the wcs side
            let _ = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);

            let _ = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            let _ = handle(
                WifiEvent::StatusResponse(3, Ok(status_response("idle"))),
                &mut model,
            );
            assert_eq!(connection_state(&model), &WifiConnectionState::Idle);
        }

        #[test]
        fn connect_poll_runs_while_wcs_still_connects() {
            let mut model = connecting_with_two_polls();
            // wcs waits up to 30 s for the association and 6 s for the IP address
            for _ in 0..36 {
                let mut cmd = handle(
                    WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                    &mut model,
                );
                assert!(has_http(&mut cmd));
            }
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);
        }

        #[test]
        fn new_connect_poll_ends_the_running_one() {
            let mut model = connecting_with_two_polls();
            let old_poll = model.wifi_connect_poll_id;
            let _ = handle(
                WifiEvent::Connect {
                    ssid: "Other".to_string(),
                    password: "secret123".to_string(),
                },
                &mut model,
            );
            let mut cmd = handle(WifiEvent::ConnectResponse(Ok(())), &mut model);
            assert!(has_timer(&mut cmd));
            assert_eq!(connect_poll_attempt(&model), 0);

            let mut cmd = handle(WifiEvent::ConnectPollTick(old_poll), &mut model);
            cmd.expect_done();
            let mut cmd = handle(
                WifiEvent::ConnectPollTick(model.wifi_connect_poll_id),
                &mut model,
            );
            assert!(has_http(&mut cmd));
        }

        #[test]
        fn connecting_answer_replaces_the_running_poll() {
            let mut model = connecting_with_two_polls();
            let old_poll = model.wifi_connect_poll_id;
            // the tick of the running poll is still pending
            if let WifiState::Ready { status, .. } = &mut model.wifi_state {
                status.state = WifiConnectionState::Failed("Connection failed".to_string());
            }
            let mut cmd = handle(
                WifiEvent::StatusResponse(2, Ok(status_response("connecting"))),
                &mut model,
            );
            assert!(has_timer(&mut cmd));
            assert_eq!(connection_state(&model), &WifiConnectionState::Connecting);

            let mut cmd = handle(WifiEvent::ConnectPollTick(old_poll), &mut model);
            cmd.expect_done();
        }
    }

    mod disconnect {
        use super::*;

        #[test]
        fn disconnect_error_sets_failed() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::DisconnectResponse(Err("disconnect failed".to_string())),
                &mut model,
            );

            if let WifiState::Ready { status, .. } = &model.wifi_state {
                assert!(matches!(
                    &status.state,
                    WifiConnectionState::Failed(msg) if msg == "disconnect failed"
                ));
            }
        }
    }

    mod forget_network {
        use super::*;

        #[test]
        fn forget_error_is_shown() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::ForgetNetworkResponse(Err(
                    "wifi-commissioning-service did not answer within 10 s".to_string(),
                )),
                &mut model,
            );
            assert_eq!(
                model.error_message.as_deref(),
                Some("wifi-commissioning-service did not answer within 10 s")
            );
        }

        #[test]
        fn saved_networks_error_is_kept_in_wifi_state() {
            let mut model = model_with_ready_state();
            let _ = handle(
                WifiEvent::SavedNetworksResponse(Err(
                    "wifi-commissioning-service did not answer within 10 s".to_string(),
                )),
                &mut model,
            );
            let WifiState::Ready {
                saved_networks_error,
                ..
            } = &model.wifi_state
            else {
                panic!("expected Ready state");
            };
            assert_eq!(
                saved_networks_error.as_deref(),
                Some("wifi-commissioning-service did not answer within 10 s")
            );
            assert_eq!(model.error_message, None);

            let response = WifiSavedNetworksResponse {
                status: "ok".to_string(),
                networks: Vec::new(),
            };
            let _ = handle(WifiEvent::SavedNetworksResponse(Ok(response)), &mut model);
            let WifiState::Ready {
                saved_networks_error,
                ..
            } = &model.wifi_state
            else {
                panic!("expected Ready state");
            };
            assert_eq!(*saved_networks_error, None);
        }

        #[test]
        fn saved_networks_response_updates_state() {
            let mut model = model_with_ready_state();
            let response = WifiSavedNetworksResponse {
                status: "ok".to_string(),
                networks: vec![
                    WifiSavedNetwork {
                        ssid: "Home".to_string(),
                        flags: "[CURRENT]".to_string(),
                    },
                    WifiSavedNetwork {
                        ssid: "Work".to_string(),
                        flags: String::new(),
                    },
                ],
            };
            let _ = handle(WifiEvent::SavedNetworksResponse(Ok(response)), &mut model);

            if let WifiState::Ready { saved_networks, .. } = &model.wifi_state {
                assert_eq!(saved_networks.len(), 2);
                assert_eq!(saved_networks[0].ssid, "Home");
                assert_eq!(saved_networks[0].flags, "[CURRENT]");
            }
        }
    }

    mod unavailable_state {
        use super::*;

        #[test]
        fn scan_on_unavailable_state_returns_done() {
            let mut model = Model::default();
            assert_eq!(model.wifi_state, WifiState::Unknown);
            let _ = handle(WifiEvent::Scan, &mut model);
            // Should not panic, just returns done
        }
    }
}
