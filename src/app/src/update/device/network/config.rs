use crux_core::Command;
use std::collections::HashMap;

use crate::{
    Effect, auth_post,
    events::Event,
    model::Model,
    types::{NetworkChangeState, NetworkConfigRequest, NetworkFormState, subnet_to_cidr},
};

use super::verification::{
    schedule_new_ip_check_timeout, schedule_new_ip_countdown_tick, schedule_new_ip_poll,
    update_network_state_and_spinner,
};

/// Success message for network configuration update
const NETWORK_CONFIG_SUCCESS: &str = "Network configuration updated";

const SET_NETWORK_CONFIG_ACTION: &str = "Set network config";

/// Handle network configuration request
pub fn handle_set_network_config(config: String, model: &mut Model) -> Command<Effect, Event> {
    // Parse the JSON config to extract metadata
    let parsed_config: Result<NetworkConfigRequest, _> = serde_json::from_str(&config);

    match parsed_config {
        Ok(mut config_req) => {
            // No request is sent, so the form must not wait for a response
            if model.auth_token.is_none() {
                return crate::handle_auth_error(model, SET_NETWORK_CONFIG_ACTION);
            }

            let is_server_addr = model.is_current_adapter(&config_req.name);

            // If we are in editing state, we might need to fix up the netmask from the form's subnet_mask
            if let NetworkFormState::Editing { form_data, .. } = &model.network_form_state
                && form_data.name == config_req.name
            {
                config_req.netmask = subnet_to_cidr(&form_data.subnet_mask);
            }

            // Store network change state for later use
            // Show modal for: current connection AND (IP changed OR switching to DHCP OR rollback explicitly enabled)
            if is_server_addr
                && (config_req.ip_changed
                    || config_req.switching_to_dhcp
                    || config_req.enable_rollback.unwrap_or(false))
            {
                model.network_change_state = NetworkChangeState::ApplyingConfig {
                    is_server_addr: true,
                    ip_changed: config_req.ip_changed || config_req.switching_to_dhcp,
                    new_ip: config_req.ip.clone().unwrap_or_default(),
                    old_ip: config_req.previous_ip.clone().unwrap_or_default(),
                    switching_to_dhcp: config_req.switching_to_dhcp,
                };
            }

            // Transition network form to submitting state
            if let Some(submitting) = model.network_form_state.to_submitting(&config_req.name) {
                model.network_form_state = submitting;
            }

            // Clear dirty flag when submitting
            model.network_form_dirty = false;

            // Clear any previous messages.
            model.success_message = None;
            model.error_message = None;

            // Send the request to backend
            let body = serde_json::to_string(&config_req).unwrap_or(config);

            auth_post!(
                Device,
                DeviceEvent,
                model,
                "/network",
                SetNetworkConfigResponse,
                SET_NETWORK_CONFIG_ACTION,
                body_string: body,
                expect_json: crate::types::SetNetworkConfigResponse
            )
        }
        Err(e) => model.set_error_and_render(format!("Invalid network config: {e}")),
    }
}

/// Handle network configuration response
pub fn handle_set_network_config_response(
    result: Result<crate::types::SetNetworkConfigResponse, String>,
    model: &mut Model,
) -> Command<Effect, Event> {
    model.stop_loading();

    match result {
        Ok(response) => {
            // Check if we are applying a config that changes IP/DHCP
            if let NetworkChangeState::ApplyingConfig {
                new_ip,
                old_ip,
                switching_to_dhcp,
                ..
            } = &model.network_change_state.clone()
            {
                if response.rollback_enabled {
                    update_network_state_and_spinner(
                        model,
                        new_ip.clone(),
                        old_ip.clone(),
                        response.ui_port,
                        response.rollback_timeout_seconds,
                        *switching_to_dhcp,
                        true,
                    );
                } else {
                    update_network_state_and_spinner(
                        model,
                        new_ip.clone(),
                        old_ip.clone(),
                        response.ui_port,
                        0,
                        *switching_to_dhcp,
                        false,
                    );
                }
            } else {
                // Not changing current connection's IP - just clear state
                model.network_change_state = NetworkChangeState::Idle;
                model.overlay_spinner.clear();
            }

            model.success_message = Some(NETWORK_CONFIG_SUCCESS.to_string());

            // Transition back to editing state with the new data as original
            if let NetworkFormState::Submitting {
                adapter_name,
                form_data,
                ..
            } = &model.network_form_state
            {
                model.network_form_state = NetworkFormState::Editing {
                    adapter_name: adapter_name.clone(),
                    original_data: form_data.clone(),
                    form_data: form_data.clone(),
                    errors: HashMap::new(),
                };
            } else {
                model.network_form_state = NetworkFormState::Idle;
            }

            // Clear rollback modal flag after config is applied
            model.should_show_rollback_modal = false;

            match &model.network_change_state {
                NetworkChangeState::WaitingForNewIp {
                    switching_to_dhcp: false,
                    rollback_timeout_seconds,
                    ..
                } => {
                    // Static IP change: poll for new IP + timeout/countdown if rollback enabled
                    let rollback = *rollback_timeout_seconds;
                    if rollback > 0 {
                        Command::all([
                            crux_core::render::render(),
                            schedule_new_ip_poll(),
                            schedule_new_ip_check_timeout(rollback),
                            schedule_new_ip_countdown_tick(),
                        ])
                    } else {
                        Command::all([crux_core::render::render(), schedule_new_ip_poll()])
                    }
                }
                NetworkChangeState::WaitingForNewIp {
                    switching_to_dhcp: true,
                    rollback_timeout_seconds,
                    ..
                } if *rollback_timeout_seconds > 0 => {
                    // DHCP change with rollback: no polling (IP unknown) but timeout + countdown
                    let rollback = *rollback_timeout_seconds;
                    Command::all([
                        crux_core::render::render(),
                        schedule_new_ip_check_timeout(rollback),
                        schedule_new_ip_countdown_tick(),
                    ])
                }
                _ => crux_core::render::render(),
            }
        }
        Err(e) => {
            model.set_error(e);
            model.network_change_state = NetworkChangeState::Idle;
            // Reset form state back to editing on failure
            if let Some(editing) = model.network_form_state.to_editing() {
                model.network_form_state = editing;
                model.network_form_dirty = true;
            }
            crux_core::render::render()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EffectTestExt,
        types::{NetworkChangeState, NetworkFormState},
    };

    #[test]
    fn request_is_sent_as_json() {
        let mut model = Model {
            auth_token: Some("token".to_string()),
            ..Default::default()
        };
        let config = r#"{
            "isServerAddr": false,
            "ipChanged": false,
            "name": "wlan0",
            "dhcp": true,
            "gateway": [],
            "dns": [],
            "switchingToDhcp": false
        }"#
        .to_string();

        let mut cmd = handle_set_network_config(config, &mut model);

        cmd.expect_render().expect_http_with(|op| {
            assert_eq!(op.url, "https://relative/network");
            let content_type = op
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("content-type"))
                .map(|h| h.value.as_str());
            assert_eq!(content_type, Some("application/json"));
        });
    }

    #[test]
    fn static_ip_with_rollback_enters_waiting_state() {
        let mut model = Model {
            current_connection_adapter: Some("eth0".to_string()),
            auth_token: Some("token".into()),
            ..Default::default()
        };
        let config = r#"{
            "isServerAddr": true,
            "ipChanged": true,
            "name": "eth0",
            "dhcp": false,
            "ip": "192.168.1.100",
            "netmask": 24,
            "gateway": [],
            "dns": [],
            "enableRollback": true,
            "switchingToDhcp": false
        }"#
        .to_string();

        let _ = handle_set_network_config(config, &mut model);

        assert!(matches!(
            model.network_change_state,
            NetworkChangeState::ApplyingConfig { .. }
        ));
    }

    #[test]
    fn static_ip_without_rollback_enters_waiting_state() {
        let mut model = Model {
            current_connection_adapter: Some("eth0".to_string()),
            auth_token: Some("token".into()),
            ..Default::default()
        };
        let config = r#"{
            "isServerAddr": true,
            "ipChanged": true,
            "name": "eth0",
            "dhcp": false,
            "ip": "192.168.1.100",
            "netmask": 24,
            "gateway": [],
            "dns": [],
            "enableRollback": false,
            "switchingToDhcp": false
        }"#
        .to_string();

        let _ = handle_set_network_config(config, &mut model);

        assert!(matches!(
            model.network_change_state,
            NetworkChangeState::ApplyingConfig { .. }
        ));
    }

    #[test]
    fn dhcp_with_rollback_enters_waiting_state() {
        let mut model = Model {
            current_connection_adapter: Some("eth0".to_string()),
            auth_token: Some("token".into()),
            ..Default::default()
        };
        let config = r#"{
            "isServerAddr": true,
            "ipChanged": true,
            "name": "eth0",
            "dhcp": true,
            "gateway": [],
            "dns": [],
            "enableRollback": true,
            "switchingToDhcp": true
        }"#
        .to_string();

        let _ = handle_set_network_config(config, &mut model);

        assert!(matches!(
            model.network_change_state,
            NetworkChangeState::ApplyingConfig { .. }
        ));
    }

    #[test]
    fn dhcp_without_rollback_goes_to_idle() {
        let mut model = Model {
            current_connection_adapter: Some("eth0".to_string()),
            auth_token: Some("token".into()),
            ..Default::default()
        };
        let config = r#"{
            "isServerAddr": true,
            "ipChanged": false,
            "name": "eth0",
            "dhcp": true,
            "gateway": [],
            "dns": [],
            "enableRollback": false,
            "switchingToDhcp": true
        }"#
        .to_string();

        let _ = handle_set_network_config(config, &mut model);

        assert!(matches!(
            model.network_change_state,
            NetworkChangeState::ApplyingConfig {
                switching_to_dhcp: true,
                ..
            }
        ));

        let result = Ok(crate::types::SetNetworkConfigResponse {
            rollback_timeout_seconds: 0,
            ui_port: 443,
            rollback_enabled: false,
        });

        let mut cmd = handle_set_network_config_response(result, &mut model);

        assert!(matches!(
            model.network_change_state,
            NetworkChangeState::Idle
        ));
        assert_eq!(
            model.overlay_spinner.text(),
            Some("Network configuration applied. Find the new IP via DHCP server or console.")
        );
        assert_eq!(model.overlay_spinner.countdown_seconds(), None);
        cmd.expect_only_render();
    }

    #[test]
    fn non_server_adapter_returns_to_idle() {
        let mut model = Model {
            network_form_state: NetworkFormState::Submitting {
                adapter_name: "wlan0".to_string(),
                form_data: crate::types::NetworkFormData {
                    name: "wlan0".to_string(),
                    ip_address: "192.168.1.100".to_string(),
                    dhcp: false,
                    subnet_mask: "255.255.255.0".to_string(),
                    dns: vec![],
                    gateways: vec![],
                },
                original_data: crate::types::NetworkFormData {
                    name: "wlan0".to_string(),
                    ip_address: "192.168.1.100".to_string(),
                    dhcp: false,
                    subnet_mask: "255.255.255.0".to_string(),
                    dns: vec![],
                    gateways: vec![],
                },
                errors: HashMap::new(),
            },
            ..Default::default()
        };

        let result = Ok(crate::types::SetNetworkConfigResponse {
            rollback_timeout_seconds: 0,
            ui_port: 80,
            rollback_enabled: false,
        });

        let _ = handle_set_network_config_response(result, &mut model);

        assert!(matches!(
            model.network_form_state,
            NetworkFormState::Editing { .. }
        ));
    }

    #[test]
    fn non_server_adapter_returns_to_editing_state() {
        let mut model = Model {
            network_form_state: NetworkFormState::Submitting {
                adapter_name: "wlan0".to_string(),
                form_data: crate::types::NetworkFormData {
                    name: "wlan0".to_string(),
                    ip_address: "192.168.1.100".to_string(),
                    dhcp: false,
                    subnet_mask: "255.255.255.0".to_string(),
                    dns: vec![],
                    gateways: vec![],
                },
                original_data: crate::types::NetworkFormData {
                    name: "wlan0".to_string(),
                    ip_address: "192.168.1.100".to_string(),
                    dhcp: false,
                    subnet_mask: "255.255.255.0".to_string(),
                    dns: vec![],
                    gateways: vec![],
                },
                errors: HashMap::new(),
            },
            ..Default::default()
        };

        let result = Ok(crate::types::SetNetworkConfigResponse {
            rollback_timeout_seconds: 0,
            ui_port: 80,
            rollback_enabled: false,
        });

        let _ = handle_set_network_config_response(result, &mut model);

        assert!(matches!(
            model.network_form_state,
            NetworkFormState::Editing { .. }
        ));
    }

    #[test]
    fn error_resets_to_editing_state() {
        let mut model = Model {
            network_form_state: NetworkFormState::Submitting {
                adapter_name: "eth0".to_string(),
                form_data: crate::types::NetworkFormData {
                    name: "eth0".to_string(),
                    ip_address: "192.168.1.100".to_string(),
                    dhcp: false,
                    subnet_mask: "255.255.255.0".to_string(),
                    dns: vec![],
                    gateways: vec![],
                },
                original_data: crate::types::NetworkFormData {
                    name: "eth0".to_string(),
                    ip_address: "192.168.1.100".to_string(),
                    dhcp: false,
                    subnet_mask: "255.255.255.0".to_string(),
                    dns: vec![],
                    gateways: vec![],
                },
                errors: HashMap::new(),
            },
            ..Default::default()
        };

        let result = Err("Failed to set config".to_string());

        let _ = handle_set_network_config_response(result, &mut model);

        assert!(matches!(
            model.network_form_state,
            NetworkFormState::Editing { .. }
        ));
        assert!(model.network_form_dirty);
        assert_eq!(model.error_message, Some("Failed to set config".into()));
    }

    #[test]
    fn save_without_session_leaves_the_form_editable() {
        let form = crate::types::NetworkFormData {
            name: "eth0".to_string(),
            ..Default::default()
        };
        let editing = NetworkFormState::Editing {
            adapter_name: "eth0".to_string(),
            form_data: form.clone(),
            original_data: form,
            errors: HashMap::new(),
        };
        let mut model = Model {
            current_connection_adapter: Some("eth0".to_string()),
            network_form_state: editing.clone(),
            network_form_dirty: true,
            ..Default::default()
        };
        let config = r#"{
            "isServerAddr": true,
            "ipChanged": false,
            "name": "eth0",
            "dhcp": true,
            "gateway": [],
            "dns": [],
            "enableRollback": true,
            "switchingToDhcp": true
        }"#
        .to_string();

        let _ = handle_set_network_config(config, &mut model);

        assert_eq!(model.network_form_state, editing);
        assert!(model.network_form_dirty);
        assert!(matches!(
            model.network_change_state,
            NetworkChangeState::Idle
        ));
        assert_eq!(
            model.error_message,
            Some("Set network config failed: Not authenticated".into())
        );
    }
}
