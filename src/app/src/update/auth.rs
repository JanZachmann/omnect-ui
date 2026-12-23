use base64::prelude::*;
use crux_core::{Command, render::render};

use crate::{
    Effect, SESSION_EXPIRED_MESSAGE, auth_post, auth_post_basic,
    events::{AuthEvent, Event, WifiEvent},
    handle_response,
    model::Model,
    types::{
        AuthToken, NetworkChangeState, SetPasswordRequest, UpdatePasswordRequest, UploadState,
        WifiState,
    },
    unauth_post,
};

/// Handle authentication-related events
pub fn handle(event: AuthEvent, model: &mut Model) -> Command<Effect, Event> {
    match event {
        AuthEvent::Login { password } => {
            let encoded = BASE64_STANDARD.encode(format!(":{password}"));
            auth_post_basic!(Auth, AuthEvent, model, "/token/login", LoginResponse, "Login",
                credentials: encoded,
                map: |token| AuthToken { token })
        }

        AuthEvent::LoginResponse(result) => {
            model.stop_loading();
            match result {
                Ok(auth) => {
                    model.auth_token = Some(auth.token);
                    model.is_authenticated = true;
                    post_auth_commands(model)
                }
                Err(e) => {
                    model.set_error(e);
                    render()
                }
            }
        }

        AuthEvent::Logout => {
            // Without a token no request is sent, and no response clears the flag
            model.is_ending_session = model.auth_token.is_some();
            auth_post!(Auth, AuthEvent, model, "/logout", LogoutResponse, "Logout")
        }

        AuthEvent::LogoutResponse(result) => {
            model.is_ending_session = false;
            handle_response!(model, result, {
                on_success: |model, ()| {
                    model.invalidate_session();
                },
            })
        }

        AuthEvent::SetPassword { password } => {
            let request = SetPasswordRequest { password };
            unauth_post!(Auth, AuthEvent, model, "/set-password", SetPasswordResponse, "Set password",
                body_json: &request,
                map: |token| AuthToken { token })
        }

        AuthEvent::SetPasswordResponse(result) => {
            model.stop_loading();
            match result {
                Ok(auth) => {
                    model.requires_password_set = false;
                    model.auth_token = Some(auth.token);
                    model.is_authenticated = true;
                    post_auth_commands(model)
                }
                Err(e) => {
                    model.set_error(e);
                    render()
                }
            }
        }

        AuthEvent::UpdatePassword {
            current_password,
            password,
        } => {
            let request = UpdatePasswordRequest {
                current_password,
                password,
            };
            model.is_ending_session = model.auth_token.is_some();
            auth_post!(Auth, AuthEvent, model, "/update-password", UpdatePasswordResponse, "Update password",
                body_json: &request
            )
        }

        // The backend ends all session tokens on a password change, also this one
        AuthEvent::UpdatePasswordResponse(result) => {
            model.is_ending_session = false;
            handle_response!(model, result, {
                on_success: |model, ()| {
                    model.invalidate_session();
                },
                success_message: "Password updated successfully",
            })
        }

        AuthEvent::CheckRequiresPasswordSet => {
            unauth_post!(Auth, AuthEvent, model, "/require-set-password", CheckRequiresPasswordSetResponse, "Check password",
                method: get,
                expect_json: bool
            )
        }

        AuthEvent::CheckRequiresPasswordSetResponse(result) => handle_response!(model, result, {
            on_success: |model, requires| {
                model.requires_password_set = requires;
            },
        }),

        AuthEvent::RestoreSession(token) => {
            model.auth_token = Some(token);
            model.is_authenticated = true;
            post_auth_commands(model)
        }

        AuthEvent::SessionExpired => {
            // Also after the session ended: the upload's own 401 can come after another one
            let upload_ended = model.firmware_upload_state == UploadState::Uploading;
            if upload_ended {
                model.firmware_upload_state = UploadState::Failed(SESSION_EXPIRED_MESSAGE.into());
                model.overlay_spinner.clear();
            }
            if !model.is_authenticated {
                return if upload_ended {
                    render()
                } else {
                    Command::done()
                };
            }
            model.invalidate_session();
            model.set_error(SESSION_EXPIRED_MESSAGE.into());
            render()
        }

        AuthEvent::Unauthorized(response) => {
            // The session message is shown once, by SessionExpired, also for a background request
            let background_error = model.background_error_message.clone();
            let response_cmd = super::update(*response, model);
            model.background_error_message = background_error;
            Command::all([response_cmd, handle(AuthEvent::SessionExpired, model)])
        }
    }
}

/// After successful authentication, fetch the healthcheck and the `WiFi` data if `WiFi` is available.
/// The healthcheck brings the acked flags of the current boot, which can differ from the ones
/// this page saw before a reboot. It is left out during a network change: its relative URL
/// reaches the old address, and its response would move the network change to the next state.
fn post_auth_commands(model: &mut Model) -> Command<Effect, Event> {
    let mut commands = vec![render()];
    if model.network_change_state == NetworkChangeState::Idle {
        commands.push(super::device::build_initial_healthcheck_cmd());
    }
    if matches!(model.wifi_state, WifiState::Ready { .. }) {
        commands.push(super::wifi::handle(WifiEvent::GetStatus, model));
        commands.push(super::wifi::handle(WifiEvent::GetSavedNetworks, model));
    }
    Command::all(commands)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EffectTestExt;

    mod login {
        use super::*;

        #[test]
        fn posts_to_login_endpoint() {
            let mut model = Model::default();
            let mut cmd = handle(
                AuthEvent::Login {
                    password: "test_password".into(),
                },
                &mut model,
            );

            // Login produces render + http effects
            cmd.expect_render().expect_http_with(|op| {
                assert_eq!(op.url, "https://relative/token/login");
                assert_eq!(op.method, "POST");
                assert!(
                    op.headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case("authorization")
                            && h.value.starts_with("Basic "))
                );
            });
        }

        #[test]
        fn sets_loading_state() {
            let mut model = Model::default();

            let _ = handle(
                AuthEvent::Login {
                    password: "test_password".into(),
                },
                &mut model,
            );

            assert!(model.is_loading);
            assert!(model.error_message.is_none());
        }

        #[test]
        fn success_sets_authenticated_and_stores_token() {
            let mut model = Model {
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::LoginResponse(Ok(AuthToken {
                    token: "test_token_123".into(),
                })),
                &mut model,
            );

            assert!(model.is_authenticated);
            assert!(!model.is_loading);
            assert_eq!(model.auth_token, Some("test_token_123".into()));
            assert!(model.error_message.is_none());
        }

        #[test]
        fn failure_sets_error_and_not_authenticated() {
            let mut model = Model {
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::LoginResponse(Err("Invalid credentials".into())),
                &mut model,
            );

            assert!(!model.is_authenticated);
            assert!(!model.is_loading);
            assert!(model.auth_token.is_none());
            assert_eq!(model.error_message, Some("Invalid credentials".into()));
        }

        #[test]
        fn clears_previous_error_on_new_attempt() {
            let mut model = Model {
                error_message: Some("Previous error".into()),
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::Login {
                    password: "test".into(),
                },
                &mut model,
            );

            assert!(model.error_message.is_none());
        }
    }

    mod logout {
        use super::*;

        #[test]
        fn without_token_does_not_mark_session_as_ending() {
            for event in [
                AuthEvent::Logout,
                AuthEvent::UpdatePassword {
                    current_password: "old".into(),
                    password: "new".into(),
                },
            ] {
                let mut model = Model {
                    is_authenticated: true,
                    ..Default::default()
                };

                let _ = handle(event, &mut model);

                assert!(!model.is_ending_session);
            }
        }

        #[test]
        fn posts_to_logout_endpoint() {
            let mut model = Model {
                is_authenticated: true,
                auth_token: Some("bearer-token".into()),
                ..Default::default()
            };
            let mut cmd = handle(AuthEvent::Logout, &mut model);

            cmd.expect_render().expect_http_with(|op| {
                assert_eq!(op.url, "https://relative/logout");
                assert_eq!(op.method, "POST");
                assert!(
                    op.headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case("authorization")
                            && h.value.starts_with("Bearer "))
                );
            });
        }

        #[test]
        fn sets_loading_state() {
            let mut model = Model {
                is_authenticated: true,
                auth_token: Some("token".into()),
                ..Default::default()
            };

            let _ = handle(AuthEvent::Logout, &mut model);

            assert!(model.is_loading);
        }

        #[test]
        fn success_clears_session() {
            let mut model = Model {
                is_authenticated: true,
                auth_token: Some("token".into()),
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(AuthEvent::LogoutResponse(Ok(())), &mut model);

            assert!(!model.is_authenticated);
            assert!(model.auth_token.is_none());
            assert!(!model.is_loading);
        }

        #[test]
        fn failure_sets_error_but_keeps_session() {
            let mut model = Model {
                is_authenticated: true,
                auth_token: Some("token".into()),
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::LogoutResponse(Err("Network error".into())),
                &mut model,
            );

            // Session remains intact on logout failure
            assert!(model.is_authenticated);
            assert!(model.auth_token.is_some());
            assert!(!model.is_loading);
            assert_eq!(model.error_message, Some("Network error".into()));
        }
    }

    mod set_password {
        use super::*;

        #[test]
        fn sets_loading_state() {
            let mut model = Model {
                requires_password_set: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::SetPassword {
                    password: "new_password".into(),
                },
                &mut model,
            );

            assert!(model.is_loading);
        }

        #[test]
        fn success_authenticates_and_clears_requires_password_set() {
            let mut model = Model {
                requires_password_set: true,
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::SetPasswordResponse(Ok(AuthToken {
                    token: "set_password_token".into(),
                })),
                &mut model,
            );

            assert!(!model.requires_password_set);
            assert!(!model.is_loading);
            assert!(model.is_authenticated);
            assert_eq!(model.auth_token, Some("set_password_token".into()));
        }

        #[test]
        fn failure_keeps_requires_password_set_and_not_authenticated() {
            let mut model = Model {
                requires_password_set: true,
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::SetPasswordResponse(Err("Password too weak".into())),
                &mut model,
            );

            assert!(model.requires_password_set);
            assert!(!model.is_loading);
            assert!(!model.is_authenticated);
            assert!(model.auth_token.is_none());
            assert_eq!(model.error_message, Some("Password too weak".into()));
        }
    }

    mod update_password {
        use super::*;

        #[test]
        fn sets_loading_state() {
            let mut model = Model {
                is_authenticated: true,
                auth_token: Some("token".into()),
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::UpdatePassword {
                    current_password: "old_pass".into(),
                    password: "new_pass".into(),
                },
                &mut model,
            );

            assert!(model.is_loading);
        }

        #[test]
        fn success_shows_success_message_and_ends_session() {
            let mut model = Model {
                is_authenticated: true,
                auth_token: Some("token".into()),
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(AuthEvent::UpdatePasswordResponse(Ok(())), &mut model);

            assert!(!model.is_loading);
            assert_eq!(
                model.success_message,
                Some("Password updated successfully".into())
            );
            assert!(!model.is_authenticated);
            assert!(model.auth_token.is_none());
        }

        #[test]
        fn failure_shows_error() {
            let mut model = Model {
                is_authenticated: true,
                auth_token: Some("token".into()),
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::UpdatePasswordResponse(Err("Current password incorrect".into())),
                &mut model,
            );

            assert!(!model.is_loading);
            assert_eq!(
                model.error_message,
                Some("Current password incorrect".into())
            );
            // Session should remain valid even on password update failure
            assert!(model.is_authenticated);
        }
    }

    mod restore_session {
        use super::*;

        #[test]
        fn sets_authenticated_and_stores_token() {
            let mut model = Model::default();

            let _ = handle(
                AuthEvent::RestoreSession("restored-token-123".into()),
                &mut model,
            );

            assert!(model.is_authenticated);
            assert_eq!(model.auth_token, Some("restored-token-123".into()));
            assert!(!model.is_loading);
            assert!(model.error_message.is_none());
        }
    }

    mod post_auth {
        use super::*;
        use crate::types::{
            FactoryReset, FactoryResetResult, FactoryResetStatus, UpdateValidationStatus,
            WifiConnectionStatus, WifiScanState,
        };

        const HEALTHCHECK_URL: &str = "https://relative/healthcheck";

        fn http_urls(mut cmd: Command<Effect, Event>) -> Vec<String> {
            cmd.effects()
                .filter_map(|e| match e {
                    Effect::Http(req) => Some(req.operation.url),
                    _ => None,
                })
                .collect()
        }

        fn token() -> AuthToken {
            AuthToken {
                token: "token".into(),
            }
        }

        #[test]
        fn login_fetches_healthcheck() {
            let mut model = Model::default();
            let cmd = handle(AuthEvent::LoginResponse(Ok(token())), &mut model);
            assert_eq!(http_urls(cmd), [HEALTHCHECK_URL]);
        }

        #[test]
        fn set_password_fetches_healthcheck() {
            let mut model = Model::default();
            let cmd = handle(AuthEvent::SetPasswordResponse(Ok(token())), &mut model);
            assert_eq!(http_urls(cmd), [HEALTHCHECK_URL]);
        }

        #[test]
        fn restore_session_fetches_healthcheck() {
            let mut model = Model::default();
            let cmd = handle(AuthEvent::RestoreSession("token".into()), &mut model);
            assert_eq!(http_urls(cmd), [HEALTHCHECK_URL]);
        }

        fn model_with_results() -> Model {
            Model {
                auth_token: Some("token".into()),
                is_authenticated: true,
                factory_reset: Some(FactoryReset {
                    keys: vec!["network".into()],
                    result: Some(FactoryResetResult {
                        status: FactoryResetStatus::Success,
                        ..Default::default()
                    }),
                }),
                update_validation_status: Some(UpdateValidationStatus {
                    status: "Succeeded".into(),
                }),
                ..Default::default()
            }
        }

        #[test]
        fn logout_clears_results_and_keeps_keys() {
            let mut model = model_with_results();

            let _ = handle(AuthEvent::LogoutResponse(Ok(())), &mut model);

            let factory_reset = model.factory_reset.expect("factory reset keys");
            assert_eq!(factory_reset.keys, ["network"]);
            assert_eq!(factory_reset.result, None);
            assert_eq!(model.update_validation_status, None);
        }

        #[test]
        fn login_in_a_running_session_keeps_results() {
            let mut model = model_with_results();

            let _ = handle(AuthEvent::LoginResponse(Ok(token())), &mut model);

            assert!(model.factory_reset.is_some_and(|f| f.result.is_some()));
            assert!(model.update_validation_status.is_some());
        }

        #[test]
        fn failed_login_fetches_nothing() {
            let mut model = Model::default();
            let cmd = handle(AuthEvent::LoginResponse(Err("denied".into())), &mut model);
            assert_eq!(http_urls(cmd), Vec::<String>::new());
        }

        #[test]
        fn login_with_wifi_fetches_healthcheck_and_wifi_data() {
            let mut model = Model {
                wifi_state: WifiState::Ready {
                    interface_name: "wlan0".into(),
                    version: None,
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
            };
            let cmd = handle(AuthEvent::LoginResponse(Ok(token())), &mut model);
            let urls = http_urls(cmd);
            assert_eq!(urls.len(), 3);
            assert!(urls.iter().any(|url| url == HEALTHCHECK_URL));
        }

        #[test]
        fn login_during_network_change_does_not_fetch_healthcheck() {
            let mut model = Model {
                network_change_state: NetworkChangeState::WaitingForNewIp {
                    new_ip: "192.168.1.200".into(),
                    old_ip: "192.168.1.100".into(),
                    attempt: 0,
                    rollback_timeout_seconds: 90,
                    ui_port: 1977,
                    switching_to_dhcp: false,
                },
                ..Default::default()
            };
            let cmd = handle(AuthEvent::LoginResponse(Ok(token())), &mut model);
            assert_eq!(http_urls(cmd), Vec::<String>::new());
        }
    }

    mod check_requires_password_set {
        use super::*;

        #[test]
        fn sends_get_to_check_endpoint() {
            let mut model = Model::default();
            let mut cmd = handle(AuthEvent::CheckRequiresPasswordSet, &mut model);

            cmd.expect_render().expect_http_with(|op| {
                assert_eq!(op.url, "https://relative/require-set-password");
                assert_eq!(op.method, "GET");
            });
        }

        #[test]
        fn sets_loading_state() {
            let mut model = Model::default();

            let _ = handle(AuthEvent::CheckRequiresPasswordSet, &mut model);

            assert!(model.is_loading);
        }

        #[test]
        fn response_true_sets_requires_password_set() {
            let mut model = Model {
                requires_password_set: false,
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::CheckRequiresPasswordSetResponse(Ok(true)),
                &mut model,
            );

            assert!(model.requires_password_set);
            assert!(!model.is_loading);
        }

        #[test]
        fn response_false_clears_requires_password_set() {
            let mut model = Model {
                requires_password_set: true,
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::CheckRequiresPasswordSetResponse(Ok(false)),
                &mut model,
            );

            assert!(!model.requires_password_set);
            assert!(!model.is_loading);
        }

        #[test]
        fn failure_sets_error() {
            let mut model = Model {
                is_loading: true,
                ..Default::default()
            };

            let _ = handle(
                AuthEvent::CheckRequiresPasswordSetResponse(Err("Server error".into())),
                &mut model,
            );

            assert!(!model.is_loading);
            assert_eq!(model.error_message, Some("Server error".into()));
        }
    }

    mod session_expiry {
        use super::*;
        use crate::{
            events::{DeviceEvent, UiEvent},
            types::{NetworkFormData, NetworkFormState, OverlaySpinnerState, TimeoutSettings},
            update::update,
        };
        use crux_http::protocol::{HttpResponse, HttpResult};

        fn logged_in() -> Model {
            Model {
                auth_token: Some("expired-token".into()),
                is_authenticated: true,
                ..Default::default()
            }
        }

        /// Answers the HTTP request of `cmd` with `status` and returns the event it sends
        fn respond(mut cmd: Command<Effect, Event>, status: u16) -> Event {
            let mut request = cmd
                .effects()
                .find_map(|e| match e {
                    Effect::Http(_) => Some(e.expect_http()),
                    _ => None,
                })
                .expect("HTTP request");
            request
                .resolve(HttpResult::Ok(
                    HttpResponse::status(status)
                        .body("Invalid credentials")
                        .build(),
                ))
                .expect("resolve HTTP request");
            cmd.events().next().expect("response event")
        }

        #[test]
        fn unauthorized_action_logs_out_with_one_message() {
            let mut model = logged_in();
            let cmd = update(
                Event::Ui(UiEvent::SaveSettings(TimeoutSettings::default())),
                &mut model,
            );

            let event = respond(cmd, 401);
            assert!(matches!(
                &event,
                Event::Auth(AuthEvent::Unauthorized(inner))
                    if **inner == Event::Ui(UiEvent::SaveSettingsResponse(Err(
                        SESSION_EXPIRED_MESSAGE.into()
                    )))
            ));

            let _ = update(event, &mut model);
            assert!(!model.is_authenticated);
            assert!(model.auth_token.is_none());
            assert!(!model.is_loading);
            assert_eq!(model.error_message, Some(SESSION_EXPIRED_MESSAGE.into()));
            assert!(model.background_error_message.is_none());
        }

        #[test]
        fn unauthorized_background_request_logs_out() {
            let mut model = logged_in();
            let cmd = update(Event::Wifi(WifiEvent::GetStatus), &mut model);

            let event = respond(cmd, 401);
            let _ = update(event, &mut model);

            assert!(!model.is_authenticated);
            assert!(model.auth_token.is_none());
            assert_eq!(model.error_message, Some(SESSION_EXPIRED_MESSAGE.into()));
            assert!(model.background_error_message.is_none());
        }

        #[test]
        fn session_expired_ends_a_running_upload() {
            let mut model = Model {
                firmware_upload_state: UploadState::Uploading,
                overlay_spinner: OverlaySpinnerState::new("Uploading firmware..."),
                ..logged_in()
            };

            let _ = handle(AuthEvent::SessionExpired, &mut model);

            assert!(!model.is_authenticated);
            assert_eq!(
                model.firmware_upload_state,
                UploadState::Failed(SESSION_EXPIRED_MESSAGE.into())
            );
            assert!(!model.overlay_spinner.is_visible());
            assert_eq!(model.error_message, Some(SESSION_EXPIRED_MESSAGE.into()));
        }

        #[test]
        fn other_errors_keep_the_session() {
            let mut model = logged_in();
            let cmd = update(
                Event::Ui(UiEvent::SaveSettings(TimeoutSettings::default())),
                &mut model,
            );

            let event = respond(cmd, 500);
            assert!(matches!(
                event,
                Event::Ui(UiEvent::SaveSettingsResponse(Err(_)))
            ));

            let _ = update(event, &mut model);
            assert!(model.is_authenticated);
        }

        #[test]
        fn wrong_login_password_is_a_normal_error() {
            let mut model = Model::default();
            let cmd = handle(
                AuthEvent::Login {
                    password: "wrong".into(),
                },
                &mut model,
            );

            let event = respond(cmd, 401);
            assert!(matches!(
                event,
                Event::Auth(AuthEvent::LoginResponse(Err(_)))
            ));
        }

        #[test]
        fn acknowledge_sends_the_session_token() {
            let mut model = logged_in();
            let mut cmd = update(Event::Device(DeviceEvent::AckRollback), &mut model);

            cmd.expect_render().expect_http_with(|op| {
                assert_eq!(op.url, "https://relative/ack-rollback");
                assert!(
                    op.headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case("authorization")
                            && h.value == "Bearer expired-token")
                );
            });
        }

        #[test]
        fn upload_401_after_the_session_ended_ends_the_upload() {
            let mut model = Model {
                firmware_upload_state: UploadState::Uploading,
                overlay_spinner: OverlaySpinnerState::new("Uploading firmware..."),
                ..Default::default()
            };

            let _ = handle(AuthEvent::SessionExpired, &mut model);

            assert_eq!(
                model.firmware_upload_state,
                UploadState::Failed(SESSION_EXPIRED_MESSAGE.into())
            );
            assert!(!model.overlay_spinner.is_visible());
        }

        #[test]
        fn failed_request_state_is_reset() {
            let form = NetworkFormData::default();
            let mut model = Model {
                network_form_state: NetworkFormState::Submitting {
                    adapter_name: "eth0".into(),
                    form_data: form.clone(),
                    original_data: form,
                    errors: std::collections::HashMap::new(),
                },
                ..logged_in()
            };

            let _ = update(
                Event::Auth(AuthEvent::Unauthorized(Box::new(Event::Device(
                    DeviceEvent::SetNetworkConfigResponse(Err(SESSION_EXPIRED_MESSAGE.into())),
                )))),
                &mut model,
            );

            assert!(!model.is_authenticated);
            assert!(matches!(
                model.network_form_state,
                NetworkFormState::Editing { .. }
            ));
        }

        #[test]
        fn session_expired_without_session_changes_nothing() {
            let mut model = Model {
                error_message: Some("previous".into()),
                ..Default::default()
            };

            let mut cmd = handle(AuthEvent::SessionExpired, &mut model);

            cmd.expect_done();
            assert_eq!(model.error_message, Some("previous".into()));
        }
    }
}
