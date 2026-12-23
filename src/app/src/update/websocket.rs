use std::collections::HashMap;

use crux_core::Command;

use crate::{
    Effect, HttpCmd, WebSocketCmd, WebSocketOutput, authenticated_response, build_url,
    events::{Event, WebSocketEvent},
    model::Model,
    parse_ods_update, process_status_response,
    types::{
        NetworkFormData, NetworkFormState,
        ods::{
            OdsFactoryReset, OdsNetworkStatus, OdsOnlineStatus, OdsSystemInfo, OdsTimeouts,
            OdsUpdateValidationStatus,
        },
    },
};

/// Handle WebSocket and WebSocket-related events
pub fn handle(event: WebSocketEvent, model: &mut Model) -> Command<Effect, Event> {
    match event {
        WebSocketEvent::SubscribeToChannels => {
            WebSocketCmd::subscribe_all().build().then_send(|output| {
                Event::WebSocket(WebSocketEvent::SubscribeResponse(match output {
                    WebSocketOutput::Error { message } => Err(message),
                    WebSocketOutput::Subscribed | WebSocketOutput::Unsubscribed => Ok(()),
                }))
            })
        }

        // The shell closes the socket without reporting it, so this close needs no session check
        WebSocketEvent::UnsubscribeFromChannels => {
            model.is_connected = false;
            Command::all([
                crux_core::render::render(),
                WebSocketCmd::unsubscribe_all().build().build(),
            ])
        }

        WebSocketEvent::SystemInfoUpdated(json) => {
            parse_ods_update!(model, json, OdsSystemInfo, system_info, "SystemInfo")
        }
        WebSocketEvent::NetworkStatusUpdated(json) => {
            parse_ods_update!(
                model,
                json,
                OdsNetworkStatus,
                "NetworkStatus",
                |m, status| {
                    m.network_status = Some(status.into());
                    m.update_current_connection_adapter();
                    sync_network_form_from_status(m);
                    crux_core::render::render()
                }
            )
        }
        WebSocketEvent::OnlineStatusUpdated(json) => {
            parse_ods_update!(model, json, OdsOnlineStatus, online_status, "OnlineStatus")
        }
        WebSocketEvent::FactoryResetUpdated(json) => {
            parse_ods_update!(model, json, OdsFactoryReset, factory_reset, "FactoryReset")
        }
        WebSocketEvent::UpdateValidationStatusUpdated(json) => {
            parse_ods_update!(
                model,
                json,
                OdsUpdateValidationStatus,
                update_validation_status,
                "UpdateValidationStatus"
            )
        }
        WebSocketEvent::TimeoutsUpdated(json) => {
            parse_ods_update!(model, json, OdsTimeouts, timeouts, "Timeouts")
        }

        WebSocketEvent::Opened => {
            model.is_connected = true;
            if model.background_error_message.as_deref() == Some(CONNECTION_LOST_MESSAGE) {
                model.background_error_message = None;
            }
            crux_core::render::render()
        }
        WebSocketEvent::Closed { code } => handle_closed(model, code),
        WebSocketEvent::SubscribeResponse(Err(message)) => {
            model.set_background_error(format!("Failed to subscribe to device updates: {message}"));
            crux_core::render::render()
        }
        // Of the session check only a 401 matters, and `authenticated_response` turns it into
        // `SessionExpired`
        // `Closed` follows an error and does the work
        WebSocketEvent::Error
        | WebSocketEvent::SubscribeResponse(Ok(()))
        | WebSocketEvent::SessionCheckResponse(_) => Command::done(),
    }
}

/// Close code the backend sends when the signing key changed, so the session has ended
pub const SESSION_ENDED_CLOSE_CODE: u16 = 1008;

/// Shown while the socket of a session is closed and the shell connects again
pub const CONNECTION_LOST_MESSAGE: &str =
    "Connection to the device lost. Live updates resume when it is back.";

/// A closed socket stops the live updates, and a refused upgrade looks the same as a lost
/// network. The session check tells them apart: it is authenticated by the session cookie,
/// as the upgrade of `/ws` is, so a 401 means the session ended.
///
/// Reboot, factory reset, update and network change close the socket on purpose and end
/// the session in their own flow, so nothing is done while one of them runs. A logout or
/// password update ends the session in its own flow too. Another close during the request
/// keeps the connection state, so it is reported on the next close if a password update
/// fails.
fn handle_closed(model: &mut Model, code: u16) -> Command<Effect, Event> {
    if model.is_ending_session {
        if code == SESSION_ENDED_CLOSE_CODE {
            model.is_connected = false;
            return crux_core::render::render();
        }
        return Command::done();
    }
    let was_connected = std::mem::replace(&mut model.is_connected, false);
    let operation_running = model.device_operation_state.is_in_progress()
        || model.network_change_state.is_in_progress();
    if !model.is_authenticated || operation_running {
        return crux_core::render::render();
    }
    // Set once per lost connection, so it does not come back after each failed attempt.
    // A socket closed because the session ended is no lost connection.
    if was_connected && code != SESSION_ENDED_CLOSE_CODE {
        model.set_background_error(CONNECTION_LOST_MESSAGE.into());
    }
    Command::all([
        crux_core::render::render(),
        HttpCmd::get(build_url("/session"))
            .build()
            .then_send(|result| {
                authenticated_response(
                    result,
                    |result| process_status_response("Session check", result),
                    |result| Event::WebSocket(WebSocketEvent::SessionCheckResponse(result)),
                )
            }),
    ])
}

/// When the form has no unsaved changes, re-initialize it from freshly updated adapter data.
/// This keeps the form in sync when external events (e.g. `WiFi` connecting) change the
/// adapter's IP/config at the OS level.
fn sync_network_form_from_status(m: &mut Model) {
    let maybe_adapter_name = if m.network_form_dirty {
        None
    } else if let NetworkFormState::Editing { adapter_name, .. } = &m.network_form_state {
        Some(adapter_name.clone())
    } else {
        None
    };
    if let Some(adapter_name) = maybe_adapter_name
        && let Some(form_data) = m
            .network_status
            .as_ref()
            .and_then(|ns| ns.network_status.iter().find(|n| n.name == adapter_name))
            .map(NetworkFormData::from)
    {
        m.network_form_state = NetworkFormState::Editing {
            adapter_name,
            form_data: form_data.clone(),
            original_data: form_data,
            errors: HashMap::new(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EffectTestExt, WebSocketOperation,
        types::{
            FactoryReset, FactoryResetStatus, OnlineStatus, OsInfo, SystemInfo,
            UpdateValidationStatus,
        },
    };

    mod subscribe {
        use super::*;

        #[test]
        fn subscribe_to_channels_emits_subscribe_all_effect() {
            let mut model = Model::default();
            let mut cmd = handle(WebSocketEvent::SubscribeToChannels, &mut model);

            // SubscribeToChannels produces a single WebSocket effect (no render wrapper)
            cmd.expect_only_web_socket_with(|op| {
                assert!(matches!(op, WebSocketOperation::SubscribeAll));
            });
        }

        fn subscribe_result(output: WebSocketOutput) -> WebSocketEvent {
            let mut model = Model::default();
            let mut cmd = handle(WebSocketEvent::SubscribeToChannels, &mut model);
            cmd.expect_one_effect()
                .expect_web_socket()
                .resolve(output)
                .expect("resolve subscribe");
            let Some(Event::WebSocket(event)) = cmd.events().next() else {
                panic!("expected WebSocket event");
            };
            event
        }

        #[test]
        fn subscribe_success_sends_ok() {
            assert_eq!(
                subscribe_result(WebSocketOutput::Subscribed),
                WebSocketEvent::SubscribeResponse(Ok(()))
            );
        }

        #[test]
        fn subscribe_error_sends_error() {
            assert_eq!(
                subscribe_result(WebSocketOutput::Error {
                    message: "boom".into()
                }),
                WebSocketEvent::SubscribeResponse(Err("boom".into()))
            );
        }

        #[test]
        fn subscribe_does_not_change_connection_state() {
            let mut model = Model::default();
            let _ = handle(WebSocketEvent::SubscribeResponse(Ok(())), &mut model);
            assert!(!model.is_connected);
        }

        #[test]
        fn subscribe_failed_reports_background_error() {
            let mut model = Model {
                is_connected: true,
                is_loading: true,
                error_message: Some("user error".into()),
                ..Default::default()
            };

            let mut cmd = handle(
                WebSocketEvent::SubscribeResponse(Err("boom".into())),
                &mut model,
            );

            cmd.expect_one_effect().expect_render();
            assert!(model.is_connected);
            assert!(model.is_loading);
            assert_eq!(model.error_message, Some("user error".into()));
            assert_eq!(
                model.background_error_message.as_deref(),
                Some("Failed to subscribe to device updates: boom")
            );
        }

        #[test]
        fn unsubscribe_from_channels_emits_unsubscribe_all_effect() {
            let mut model = Model::default();
            let mut cmd = handle(WebSocketEvent::UnsubscribeFromChannels, &mut model);

            cmd.expect_render().expect_web_socket_with(|op| {
                assert!(matches!(op, WebSocketOperation::UnsubscribeAll));
            });
        }
    }

    mod connection {
        use super::*;
        use crate::{
            SESSION_EXPIRED_MESSAGE,
            events::AuthEvent,
            types::{DeviceOperationState, NetworkChangeState},
        };
        use crux_http::protocol::{HttpResponse, HttpResult};

        /// Close code of a connection lost without a close frame
        const ABNORMAL_CLOSE_CODE: u16 = 1006;

        fn session_model() -> Model {
            Model {
                is_authenticated: true,
                auth_token: Some("token".into()),
                is_connected: true,
                ..Default::default()
            }
        }

        fn has_http(cmd: &mut Command<Effect, Event>) -> bool {
            cmd.effects().any(|e| matches!(e, Effect::Http(_)))
        }

        #[test]
        fn opened_sets_connected_and_clears_connection_lost_error() {
            let mut model = Model {
                background_error_message: Some(CONNECTION_LOST_MESSAGE.into()),
                ..Default::default()
            };

            let mut cmd = handle(WebSocketEvent::Opened, &mut model);

            cmd.expect_one_effect().expect_render();
            assert!(model.is_connected);
            assert_eq!(model.background_error_message, None);
        }

        #[test]
        fn opened_keeps_other_background_error() {
            let mut model = Model {
                background_error_message: Some("Failed to parse OnlineStatus".into()),
                ..Default::default()
            };

            let _ = handle(WebSocketEvent::Opened, &mut model);

            assert_eq!(
                model.background_error_message.as_deref(),
                Some("Failed to parse OnlineStatus")
            );
        }

        #[test]
        fn error_then_closed_shows_error() {
            let mut model = session_model();

            let mut cmd = handle(WebSocketEvent::Error, &mut model);
            cmd.expect_no_effects();
            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: ABNORMAL_CLOSE_CODE,
                },
                &mut model,
            );

            assert!(!model.is_connected);
            assert_eq!(
                model.background_error_message.as_deref(),
                Some(CONNECTION_LOST_MESSAGE)
            );
            assert!(has_http(&mut cmd));
        }

        #[test]
        fn unsubscribe_clears_connected_without_session_check() {
            let mut model = session_model();

            let mut cmd = handle(WebSocketEvent::UnsubscribeFromChannels, &mut model);

            assert!(!model.is_connected);
            assert_eq!(model.background_error_message, None);
            assert!(!has_http(&mut cmd));
        }

        #[test]
        fn closed_after_finished_device_operation_checks_session() {
            for state in [
                DeviceOperationState::ReconnectionSuccessful {
                    operation: "Reboot".into(),
                },
                DeviceOperationState::ReconnectionFailed {
                    operation: "Reboot".into(),
                    reason: "timeout".into(),
                },
            ] {
                let mut model = Model {
                    device_operation_state: state.clone(),
                    ..session_model()
                };

                let mut cmd = handle(
                    WebSocketEvent::Closed {
                        code: ABNORMAL_CLOSE_CODE,
                    },
                    &mut model,
                );

                assert!(has_http(&mut cmd), "state {state:?}");
            }
        }

        #[test]
        fn closed_with_session_shows_error_and_checks_session() {
            let mut model = Model {
                is_loading: true,
                error_message: Some("user error".into()),
                ..session_model()
            };

            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: ABNORMAL_CLOSE_CODE,
                },
                &mut model,
            );

            assert!(!model.is_connected);
            assert!(model.is_loading);
            assert_eq!(model.error_message, Some("user error".into()));
            assert_eq!(
                model.background_error_message.as_deref(),
                Some(CONNECTION_LOST_MESSAGE)
            );
            cmd.expect_render().expect_http_with(|op| {
                assert_eq!(op.method, "GET");
                assert!(op.url.ends_with("/session"), "url: {}", op.url);
                // The check uses the session cookie, as the upgrade of /ws does
                assert!(
                    !op.headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case("authorization"))
                );
            });
        }

        #[test]
        fn failed_reconnect_does_not_show_error_again() {
            let mut model = Model {
                is_connected: false,
                ..session_model()
            };

            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: ABNORMAL_CLOSE_CODE,
                },
                &mut model,
            );

            assert_eq!(model.background_error_message, None);
            assert!(has_http(&mut cmd));
        }

        #[test]
        fn closed_without_session_does_nothing_else() {
            let mut model = Model {
                is_connected: true,
                ..Default::default()
            };

            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: ABNORMAL_CLOSE_CODE,
                },
                &mut model,
            );

            assert!(!model.is_connected);
            assert_eq!(model.background_error_message, None);
            assert!(!has_http(&mut cmd));
        }

        #[test]
        fn closed_because_session_ended_checks_session_without_error() {
            let mut model = session_model();

            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: SESSION_ENDED_CLOSE_CODE,
                },
                &mut model,
            );

            assert!(!model.is_connected);
            assert_eq!(model.background_error_message, None);
            assert!(has_http(&mut cmd));
        }

        fn session_ending_events() -> [(AuthEvent, AuthEvent); 2] {
            [
                (
                    AuthEvent::Logout,
                    AuthEvent::LogoutResponse(Err("Network error".into())),
                ),
                (
                    AuthEvent::UpdatePassword {
                        current_password: "old".into(),
                        password: "new".into(),
                    },
                    AuthEvent::UpdatePasswordResponse(Err("Network error".into())),
                ),
            ]
        }

        fn closed(code: u16, model: &mut Model) -> Command<Effect, Event> {
            handle(WebSocketEvent::Closed { code }, model)
        }

        #[test]
        fn lost_connection_during_failed_logout_or_password_update_is_reported() {
            for (request, response) in session_ending_events() {
                let mut model = session_model();
                let _ = crate::update::update(Event::Auth(request), &mut model);

                let mut cmd = closed(ABNORMAL_CLOSE_CODE, &mut model);

                assert!(model.is_connected);
                assert_eq!(model.background_error_message, None);
                assert!(!has_http(&mut cmd));

                // The failed request keeps the session, and the failed reconnect reports the
                // lost connection
                let _ = crate::update::update(Event::Auth(response), &mut model);
                let mut cmd = closed(ABNORMAL_CLOSE_CODE, &mut model);

                assert_eq!(
                    model.background_error_message.as_deref(),
                    Some(CONNECTION_LOST_MESSAGE)
                );
                assert!(has_http(&mut cmd));
            }
        }

        #[test]
        fn session_end_during_failed_logout_or_password_update_is_no_lost_connection() {
            for (request, response) in session_ending_events() {
                let mut model = session_model();
                let _ = crate::update::update(Event::Auth(request), &mut model);

                let mut cmd = closed(SESSION_ENDED_CLOSE_CODE, &mut model);

                assert!(!model.is_connected);
                assert!(!has_http(&mut cmd));

                // The backend ended the session although the request failed, so the refused
                // reconnect only checks the session
                let _ = crate::update::update(Event::Auth(response), &mut model);
                let mut cmd = closed(ABNORMAL_CLOSE_CODE, &mut model);

                assert_eq!(model.background_error_message, None);
                assert!(has_http(&mut cmd));
            }
        }

        #[test]
        fn closed_during_device_operation_is_ignored() {
            let mut model = Model {
                device_operation_state: DeviceOperationState::Rebooting,
                ..session_model()
            };

            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: ABNORMAL_CLOSE_CODE,
                },
                &mut model,
            );

            assert!(!model.is_connected);
            assert_eq!(model.background_error_message, None);
            assert!(!has_http(&mut cmd));
        }

        #[test]
        fn closed_during_network_change_is_ignored() {
            for state in [
                NetworkChangeState::ApplyingConfig {
                    is_server_addr: true,
                    ip_changed: true,
                    new_ip: "192.168.0.2".into(),
                    old_ip: "192.168.0.1".into(),
                    switching_to_dhcp: false,
                },
                NetworkChangeState::WaitingForNewIp {
                    new_ip: "192.168.0.2".into(),
                    old_ip: "192.168.0.1".into(),
                    attempt: 0,
                    rollback_timeout_seconds: 90,
                    ui_port: 1977,
                    switching_to_dhcp: false,
                },
                NetworkChangeState::NewIpReachable {
                    new_ip: "192.168.0.2".into(),
                    ui_port: 1977,
                },
                NetworkChangeState::WaitingForOldIp {
                    old_ip: "192.168.0.1".into(),
                    ui_port: 1977,
                    attempt: 0,
                },
            ] {
                let mut model = Model {
                    network_change_state: state.clone(),
                    ..session_model()
                };

                let mut cmd = handle(
                    WebSocketEvent::Closed {
                        code: ABNORMAL_CLOSE_CODE,
                    },
                    &mut model,
                );

                assert!(!model.is_connected, "state {state:?}");
                assert_eq!(model.background_error_message, None, "state {state:?}");
                assert!(!has_http(&mut cmd), "state {state:?}");
            }
        }

        #[test]
        fn closed_after_network_change_timeout_checks_session() {
            let mut model = Model {
                network_change_state: NetworkChangeState::NewIpTimeout {
                    new_ip: "192.168.0.2".into(),
                    old_ip: "192.168.0.1".into(),
                    ui_port: 1977,
                    switching_to_dhcp: false,
                },
                ..session_model()
            };

            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: ABNORMAL_CLOSE_CODE,
                },
                &mut model,
            );

            assert!(has_http(&mut cmd));
        }

        fn session_check_event(status: u16) -> Event {
            let mut model = session_model();
            let mut cmd = handle(
                WebSocketEvent::Closed {
                    code: ABNORMAL_CLOSE_CODE,
                },
                &mut model,
            );
            let mut request = cmd
                .effects()
                .find_map(|e| match e {
                    Effect::Http(request) => Some(request),
                    _ => None,
                })
                .expect("session check request");
            request
                .resolve(HttpResult::Ok(HttpResponse::status(status).build()))
                .expect("resolve session check");
            cmd.events().next().expect("session check event")
        }

        #[test]
        fn session_check_401_ends_session() {
            let event = session_check_event(401);
            let Event::Auth(AuthEvent::Unauthorized(_)) = &event else {
                panic!("expected Unauthorized, got {event:?}");
            };

            let mut model = session_model();
            let _ = crate::update::update(event, &mut model);
            assert!(!model.is_authenticated);
            assert_eq!(model.auth_token, None);
            assert_eq!(
                model.error_message.as_deref(),
                Some(SESSION_EXPIRED_MESSAGE)
            );
        }

        #[test]
        fn session_check_success_keeps_session() {
            let event = session_check_event(204);
            assert_eq!(
                event,
                Event::WebSocket(WebSocketEvent::SessionCheckResponse(Ok(())))
            );

            let mut model = session_model();
            let _ = crate::update::update(event, &mut model);
            assert!(model.is_authenticated);
        }
    }

    mod system_info {
        use super::*;

        #[test]
        fn updates_system_info() {
            let mut model = Model::default();

            let json = r#"{"os": {"name": "Linux", "version": "5.10"}, "azure_sdk_version": "1.0", "omnect_device_service_version": "2.0", "boot_time": "2024-01-01T00:00:00Z", "hostname": "omnect-device"}"#;

            let expected_info = SystemInfo {
                os: OsInfo {
                    name: "Linux".into(),
                    version: "5.10".into(),
                },
                azure_sdk_version: "1.0".into(),
                omnect_device_service_version: "2.0".into(),
                boot_time: Some("2024-01-01T00:00:00Z".into()),
                hostname: "omnect-device".into(),
            };

            let _ = handle(WebSocketEvent::SystemInfoUpdated(json.into()), &mut model);

            assert_eq!(model.system_info, Some(expected_info));
        }
    }

    mod online_status {
        use super::*;

        #[test]
        fn updates_online_status_to_online() {
            let mut model = Model::default();

            let _ = handle(
                WebSocketEvent::OnlineStatusUpdated(r#"{"iothub": true}"#.into()),
                &mut model,
            );

            assert_eq!(model.online_status, Some(OnlineStatus { iothub: true }));
        }

        #[test]
        fn invalid_payload_keeps_state_of_user_action() {
            let mut model = Model {
                is_loading: true,
                error_message: Some("user error".into()),
                ..Default::default()
            };

            let _ = handle(
                WebSocketEvent::OnlineStatusUpdated("not json".into()),
                &mut model,
            );

            assert!(model.is_loading);
            assert_eq!(model.error_message, Some("user error".into()));
            assert!(
                model
                    .background_error_message
                    .as_deref()
                    .is_some_and(|e| e.starts_with("Failed to parse OnlineStatus"))
            );
        }
    }

    mod factory_reset {
        use super::*;

        #[test]
        fn updates_factory_reset_status() {
            let mut model = Model::default();

            let json = r#"{"keys": ["test_key"], "result": null}"#;

            let expected_status = FactoryReset {
                keys: vec!["test_key".into()],
                result: None,
            };

            let _ = handle(WebSocketEvent::FactoryResetUpdated(json.into()), &mut model);

            assert_eq!(model.factory_reset, Some(expected_status));
        }

        fn parse_result(json: &str) -> crate::types::FactoryResetResult {
            let mut model = Model::default();
            let _ = handle(WebSocketEvent::FactoryResetUpdated(json.into()), &mut model);
            model
                .factory_reset
                .expect("factory_reset should be set")
                .result
                .expect("result should be set")
        }

        #[test]
        fn parses_successful_result() {
            let result = parse_result(
                r#"{"keys":["network"],"result":{"status":0,"error":null,"context":null,"paths":["network"],"data_wiped":true}}"#,
            );

            assert_eq!(result.status, FactoryResetStatus::Success);
            assert_eq!(result.error, None);
            assert_eq!(result.context, None);
            assert_eq!(result.paths, vec!["network"]);
            assert!(result.data_wiped);
        }

        #[test]
        fn parses_error_result_with_message() {
            let result = parse_result(
                r#"{"keys":["network"],"result":{"status":2,"error":"format failed","context":"factory partition","paths":[],"data_wiped":true}}"#,
            );

            assert_eq!(result.status, FactoryResetStatus::Error);
            assert_eq!(result.error.as_deref(), Some("format failed"));
            assert_eq!(result.context.as_deref(), Some("factory partition"));
            assert!(result.data_wiped);
        }

        #[test]
        fn parses_warning_result() {
            let result = parse_result(
                r#"{"keys":["network"],"result":{"status":4,"error":null,"context":"second format attempt","paths":[],"data_wiped":true}}"#,
            );

            assert_eq!(result.status, FactoryResetStatus::Warning);
        }

        #[test]
        fn abort_before_wipe_reports_data_not_wiped() {
            let result = parse_result(
                r#"{"keys":["network"],"result":{"status":1,"error":"factory reset mode 4 is not supported","context":null,"paths":[],"data_wiped":false}}"#,
            );

            assert_eq!(result.status, FactoryResetStatus::Invalid);
            assert!(!result.data_wiped);
        }

        #[test]
        fn config_error_maps_to_config_error() {
            let result = parse_result(
                r#"{"keys":["network"],"result":{"status":3,"error":"bad config","context":null,"paths":[],"data_wiped":false}}"#,
            );

            assert_eq!(result.status, FactoryResetStatus::ConfigError);
        }

        #[test]
        fn unknown_status_codes_parse_as_unrecognized() {
            for code in [5, u32::MAX] {
                let result = parse_result(&format!(
                    r#"{{"keys":["network"],"result":{{"status":{code},"error":null,"context":null,"paths":[],"data_wiped":false}}}}"#
                ));

                assert_eq!(
                    result.status,
                    FactoryResetStatus::Unrecognized,
                    "code {code}"
                );
            }
        }

        #[test]
        fn missing_optional_keys_fall_back_to_defaults() {
            let result = parse_result(r#"{"keys":["network"],"result":{"status":0}}"#);

            assert_eq!(result.status, FactoryResetStatus::Success);
            assert_eq!(result.error, None);
            assert_eq!(result.context, None);
            assert_eq!(result.paths, Vec::<String>::new());
            assert!(!result.data_wiped);
        }
    }

    mod update_validation {
        use super::*;

        #[test]
        fn updates_validation_status() {
            let mut model = Model::default();

            let json = r#"{"status": "Succeeded"}"#;

            let expected_status = UpdateValidationStatus {
                status: "Succeeded".into(),
            };

            let _ = handle(
                WebSocketEvent::UpdateValidationStatusUpdated(json.into()),
                &mut model,
            );

            assert_eq!(model.update_validation_status, Some(expected_status));
        }
    }

    mod timeouts {
        use super::*;
        use crate::types::{TimeoutDuration, Timeouts};

        #[test]
        fn updates_timeouts() {
            let mut model = Model::default();

            let json = r#"{"wait_online_timeout": {"nanos": 0, "secs": 300}}"#;

            let expected_timeouts = Timeouts {
                wait_online_timeout: TimeoutDuration {
                    nanos: 0,
                    secs: 300,
                },
            };

            let _ = handle(WebSocketEvent::TimeoutsUpdated(json.into()), &mut model);

            assert_eq!(model.timeouts, Some(expected_timeouts));
        }
    }

    mod network_status {
        use super::*;
        use crate::types::{DeviceNetwork, InternetProtocol, IpAddress, NetworkStatus};

        #[test]
        fn updates_network_status() {
            let mut model = Model::default();

            let json = r#"{
                "network_status": [{
                    "name": "eth0",
                    "mac": "00:11:22:33:44:55",
                    "online": true,
                    "file": "/etc/network/interfaces",
                    "ipv4": {
                        "addrs": [{
                            "addr": "192.168.1.100",
                            "dhcp": false,
                            "prefix_len": 24
                        }],
                        "dns": [],
                        "gateways": []
                    }
                }]
            }"#;

            let expected_status = NetworkStatus {
                network_status: vec![DeviceNetwork {
                    name: "eth0".to_string(),
                    mac: "00:11:22:33:44:55".to_string(),
                    online: true,
                    file: Some("/etc/network/interfaces".to_string()),
                    ipv4: InternetProtocol {
                        addrs: vec![IpAddress {
                            addr: "192.168.1.100".to_string(),
                            dhcp: false,
                            prefix_len: 24,
                        }],
                        dns: vec![],
                        gateways: vec![],
                    },
                }],
            };

            let _ = handle(
                WebSocketEvent::NetworkStatusUpdated(json.into()),
                &mut model,
            );

            assert_eq!(model.network_status, Some(expected_status));
        }
    }
}
