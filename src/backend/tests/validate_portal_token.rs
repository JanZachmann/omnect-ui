use actix_web::{App, http::header::ContentType, test, web};
use omnect_ui::{
    api::Api,
    auth::PasswordService,
    config::AppConfig,
    keycloak_client::{TokenClaims, VerifyTokenError},
};

#[mockall_double::double]
use omnect_ui::{
    keycloak_client::SingleSignOnProvider, omnect_device_service_client::DeviceServiceClient,
};

// actix's test service uses Rc internally, so the returned future cannot be Send.
#[allow(clippy::future_not_send)]
async fn call_validate(
    api: Api<DeviceServiceClient, SingleSignOnProvider>,
) -> actix_web::dev::ServiceResponse {
    call_validate_with_payload(api, "dummy").await
}

#[allow(clippy::future_not_send)]
#[expect(clippy::await_holding_lock)]
async fn call_validate_with_payload(
    api: Api<DeviceServiceClient, SingleSignOnProvider>,
    payload: impl Into<actix_web::web::Bytes>,
) -> actix_web::dev::ServiceResponse {
    // The endpoint validates only while no password is set
    let _lock = PasswordService::lock_for_test();
    let _ = std::fs::remove_file(&AppConfig::get().paths.password_file);

    let app = test::init_service(App::new().app_data(web::Data::new(api)).route(
        "/validate",
        web::post().to(Api::<DeviceServiceClient, SingleSignOnProvider>::validate_portal_token),
    ))
    .await;
    let req = test::TestRequest::post()
        .uri("/validate")
        .insert_header(ContentType::plaintext())
        .set_payload(payload)
        .to_request();
    test::call_service(&app, req).await
}

fn make_claims(role: &str, tenant: &str, fleets: Option<Vec<&str>>) -> TokenClaims {
    TokenClaims {
        roles: Some(vec![role.to_string()]),
        tenant_list: Some(vec![tenant.to_string()]),
        fleet_list: fleets.map(|fs| {
            fs.into_iter()
                .map(std::string::ToString::to_string)
                .collect()
        }),
    }
}

fn make_api(
    fleet_id: &'static str,
    claims: TokenClaims,
) -> Api<DeviceServiceClient, SingleSignOnProvider> {
    let mut device_service_client_mock = DeviceServiceClient::default();
    device_service_client_mock
        .expect_fleet_id()
        .returning(move || Box::pin(async move { Ok(fleet_id.to_string()) }));
    let mut single_sign_on_provider_mock = SingleSignOnProvider::default();
    single_sign_on_provider_mock
        .expect_verify_token()
        .returning(move |_| {
            let claims = claims.clone();
            Box::pin(async move { Ok(claims) })
        });

    Api {
        service_client: device_service_client_mock,
        single_sign_on: single_sign_on_provider_mock,
    }
}

fn make_api_with_error(
    error: fn() -> VerifyTokenError,
) -> Api<DeviceServiceClient, SingleSignOnProvider> {
    let mut single_sign_on_provider_mock = SingleSignOnProvider::default();
    single_sign_on_provider_mock
        .expect_verify_token()
        .returning(move |_| Box::pin(async move { Err(error()) }));

    Api {
        service_client: DeviceServiceClient::default(),
        single_sign_on: single_sign_on_provider_mock,
    }
}

#[allow(clippy::future_not_send)]
async fn assert_status(
    api: Api<DeviceServiceClient, SingleSignOnProvider>,
    expected: actix_web::http::StatusCode,
) {
    let resp = call_validate(api).await;
    assert_eq!(resp.status(), expected);
}

#[tokio::test]
async fn validate_portal_token_fleet_admin_should_succeed() {
    let claims = make_claims("FleetAdministrator", "cp", None);
    let api = make_api("Fleet1", claims);
    assert_status(api, actix_web::http::StatusCode::OK).await;
}

#[tokio::test]
async fn validate_portal_token_fleet_admin_invalid_tenant_should_fail() {
    let claims = make_claims("FleetAdministrator", "invalid_tenant", None);
    let api = make_api("Fleet1", claims);
    assert_status(api, actix_web::http::StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn validate_portal_token_fleet_operator_should_succeed() {
    let claims = make_claims("FleetOperator", "cp", Some(vec!["Fleet1", "Fleet2"]));
    let api = make_api("Fleet1", claims);
    assert_status(api, actix_web::http::StatusCode::OK).await;
}

#[tokio::test]
async fn validate_portal_token_fleet_operator_invalid_fleet_should_fail() {
    let claims = make_claims("FleetOperator", "cp", Some(vec!["Fleet2"]));
    let api = make_api("Fleet1", claims);
    assert_status(api, actix_web::http::StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn validate_portal_token_fleet_observer_should_fail() {
    let claims = make_claims("FleetObserver", "cp", None);
    let api = make_api("Fleet1", claims);
    assert_status(api, actix_web::http::StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn validate_portal_token_provider_unavailable_should_return_503() {
    let api = make_api_with_error(|| {
        VerifyTokenError::ProviderUnavailable(anyhow::anyhow!("connection refused"))
    });
    let resp = call_validate(api).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let body = test::read_body(resp).await;
    assert_eq!(
        body,
        "Keycloak is not reachable or sent no valid realm key".as_bytes()
    );
}

#[tokio::test]
async fn validate_portal_token_invalid_token_should_return_401() {
    let api = make_api_with_error(|| {
        VerifyTokenError::InvalidToken(anyhow::anyhow!("invalid signature"))
    });
    assert_status(api, actix_web::http::StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn validate_portal_token_fleet_id_unavailable_should_return_503() {
    let mut device_service_client_mock = DeviceServiceClient::default();
    device_service_client_mock
        .expect_fleet_id()
        .returning(|| Box::pin(async { Err(anyhow::anyhow!("connection refused")) }));
    let mut single_sign_on_provider_mock = SingleSignOnProvider::default();
    single_sign_on_provider_mock
        .expect_verify_token()
        .returning(|_| {
            let claims = make_claims("FleetOperator", "cp", Some(vec!["Fleet1"]));
            Box::pin(async move { Ok(claims) })
        });
    let api = Api {
        service_client: device_service_client_mock,
        single_sign_on: single_sign_on_provider_mock,
    };
    let resp = call_validate(api).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let body = test::read_body(resp).await;
    assert_eq!(body, "the fleet id of the device cannot be read".as_bytes());
}

#[tokio::test]
async fn validate_portal_token_oversized_body_should_return_413() {
    // Mocks without expectations panic if the handler runs.
    let api = Api {
        service_client: DeviceServiceClient::default(),
        single_sign_on: SingleSignOnProvider::default(),
    };
    let resp = call_validate_with_payload(api, vec![b'a'; 300 * 1024]).await;
    assert_eq!(
        resp.status(),
        actix_web::http::StatusCode::PAYLOAD_TOO_LARGE
    );
}
