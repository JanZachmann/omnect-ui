// Actix handler signatures require async and use !Send futures by design
#![allow(
    clippy::future_not_send,
    clippy::needless_pass_by_value,
    clippy::unused_async,
    clippy::unused_async_trait_impl
)]

use crate::{
    config::AppConfig,
    http_client::{handle_service_result, is_timeout, service_error_response},
    keycloak_client::{SingleSignOnProvider, VerifyTokenError},
    omnect_device_service_client::{DeviceServiceClient, FactoryReset, RunUpdate},
    services::{
        auth::{
            AuthorizationService, PasswordService, RestoreFailed, SigningKey, TokenManager,
            authorization::FleetIdUnavailable,
        },
        firmware::FirmwareService,
        marker,
        network::{NetworkConfigRequest, NetworkConfigService},
        settings::SettingsService,
    },
    wifi_commissioning_client::{
        WifiCommissioningClient, WifiConnectRequest, WifiForgetRequest, WifiService,
    },
};
use actix_files::NamedFile;
use actix_multipart::Multipart;
use actix_session::Session;
use actix_web::{FromRequest, HttpRequest, HttpResponse, Responder, web};
use actix_web_httpauth::extractors::bearer::BearerAuth;
use anyhow::Result;
use futures_util::StreamExt;
use log::{debug, error};
pub use omnect_ui_core::types::{SetPasswordRequest, UpdatePasswordRequest};
use serde_valid::Validate;
use std::collections::HashMap;

/// The only validation rule of the password requests is a minimum length of 1
const EMPTY_PASSWORD_ERROR: &str = "password must not be empty";

pub type StaticResources = HashMap<&'static str, static_files::Resource>;

#[derive(Clone)]
pub struct Api<ServiceClient, SingleSignOn>
where
    ServiceClient: DeviceServiceClient,
    SingleSignOn: SingleSignOnProvider,
{
    pub service_client: ServiceClient,
    pub single_sign_on: SingleSignOn,
}

impl<ServiceClient, SingleSignOn> Api<ServiceClient, SingleSignOn>
where
    ServiceClient: DeviceServiceClient,
    SingleSignOn: SingleSignOnProvider,
{
    pub async fn new(service_client: ServiceClient, single_sign_on: SingleSignOn) -> Result<Self> {
        Ok(Self {
            service_client,
            single_sign_on,
        })
    }

    pub async fn index(
        _api: web::Data<Self>,
        static_resources: web::Data<StaticResources>,
    ) -> actix_web::Result<HttpResponse> {
        debug!("index() called");

        let Some(index_html) = static_resources.get("index.html") else {
            return Err(actix_web::error::ErrorNotFound(
                "index.html not found in embedded resources",
            ));
        };

        Ok(HttpResponse::Ok()
            .content_type(index_html.mime_type)
            .body(index_html.data.to_vec()))
    }

    pub async fn config() -> actix_web::Result<NamedFile> {
        Ok(NamedFile::open(&AppConfig::get().paths.app_config_path)?)
    }

    pub async fn healthcheck(api: web::Data<Self>) -> impl Responder {
        debug!("healthcheck() called");

        match api.service_client.healthcheck_info().await {
            Ok(info) if info.version_info.mismatch => HttpResponse::ServiceUnavailable()
                .insert_header(("Access-Control-Allow-Origin", "*"))
                .json(&info),
            Ok(info) => HttpResponse::Ok()
                .insert_header(("Access-Control-Allow-Origin", "*"))
                .json(&info),
            Err(e) => {
                error!("healthcheck failed: {e:#}");
                HttpResponse::InternalServerError()
                    .insert_header(("Access-Control-Allow-Origin", "*"))
                    .body(e.to_string())
            }
        }
    }

    pub async fn republish(api: web::Data<Self>) -> impl Responder {
        debug!("republish() called");
        handle_service_result(api.service_client.republish().await, "republish")
    }

    pub async fn factory_reset(
        body: web::Json<FactoryReset>,
        api: web::Data<Self>,
        session: Session,
    ) -> impl Responder {
        debug!("factory_reset() called: {body:?}");

        let result = api.service_client.factory_reset(body.into_inner()).await;

        if result.is_ok() {
            session.purge();
        }

        handle_service_result(result, "factory_reset")
    }

    pub async fn reboot(api: web::Data<Self>) -> impl Responder {
        debug!("reboot() called");
        handle_service_result(api.service_client.reboot().await, "reboot")
    }

    pub async fn token(session: Session, signing_key: web::ReqData<SigningKey>) -> impl Responder {
        debug!("token() called");

        NetworkConfigService::cancel_rollback();
        Self::session_token(session, &signing_key)
    }

    /// Ends all issued tokens if the request is authenticated. The route is
    /// public, so a logout with an expired token still clears the session.
    pub async fn logout(
        req: HttpRequest,
        session: Session,
        token_manager: web::Data<TokenManager>,
    ) -> impl Responder {
        debug!("logout() called");

        let session_token = session.get::<String>("token").ok().flatten();
        let bearer_token = BearerAuth::extract(&req).await.ok();
        let authenticated = session_token
            .iter()
            .map(String::as_str)
            .chain(bearer_token.as_ref().map(BearerAuth::token))
            .any(|token| token_manager.verify_token(token));

        if authenticated {
            token_manager.rotate();
        }
        session.purge();
        HttpResponse::Ok().finish()
    }

    /// Answers only when the session is valid; `AuthMw` rejects the request otherwise
    pub async fn session() -> impl Responder {
        HttpResponse::NoContent().finish()
    }

    pub async fn version() -> impl Responder {
        HttpResponse::Ok().body(env!("CARGO_PKG_VERSION"))
    }

    pub async fn upload_firmware_file(mut payload: Multipart) -> impl Responder {
        debug!("upload_firmware_file() called");

        while let Some(item) = payload.next().await {
            let field = match item {
                Ok(field) => field,
                Err(e) => return HttpResponse::BadRequest().body(e.to_string()),
            };

            if field.name() == Some("file") {
                return handle_service_result(
                    FirmwareService::receive_firmware(field).await,
                    "upload_firmware_file",
                );
            }
        }

        HttpResponse::BadRequest().body("Missing file field")
    }

    pub async fn load_update(api: web::Data<Self>) -> impl Responder {
        debug!("load_update() called");

        handle_service_result(
            FirmwareService::load_update(&api.service_client).await,
            "load_update",
        )
    }

    pub async fn run_update(body: web::Json<RunUpdate>, api: web::Data<Self>) -> impl Responder {
        debug!("run_update() called with validate_iothub_connection: {body:?}");
        handle_service_result(
            FirmwareService::run_update(&api.service_client, body.into_inner()).await,
            "run_update",
        )
    }

    pub async fn set_password(
        body: web::Json<SetPasswordRequest>,
        session: Session,
        token_manager: web::Data<TokenManager>,
    ) -> impl Responder {
        debug!("set_password() called");

        if body.validate().is_err() {
            return HttpResponse::BadRequest().body(EMPTY_PASSWORD_ERROR);
        }

        if PasswordService::password_exists() {
            return HttpResponse::Found()
                .append_header(("Location", "/login"))
                .finish();
        }

        let portal_validated = session
            .get::<bool>("portal_validated")
            .unwrap_or(None)
            .unwrap_or(false);
        if !portal_validated {
            return HttpResponse::Unauthorized().body("portal authentication required");
        }

        if let Err(e) = PasswordService::store_or_update_password(&body.password) {
            error!("set_password failed: {e:#}");
            return HttpResponse::InternalServerError().body(e.to_string());
        }

        Self::session_token(session, &token_manager.signing_key())
    }

    pub async fn update_password(
        body: web::Json<UpdatePasswordRequest>,
        session: Session,
        token_manager: web::Data<TokenManager>,
    ) -> impl Responder {
        debug!("update_password() called");

        if body.validate().is_err() {
            return HttpResponse::BadRequest().body(EMPTY_PASSWORD_ERROR);
        }

        if let Err(e) = PasswordService::validate_password(&body.current_password) {
            error!("validate_password failed: {e:#}");
            return HttpResponse::BadRequest().body("current password is not correct");
        }

        let result = PasswordService::store_or_update_password(&body.password);

        if Self::password_may_have_changed(&result) {
            token_manager.rotate();
            session.purge();
        }

        handle_service_result(result, "update_password")
    }

    fn password_may_have_changed(store_result: &Result<()>) -> bool {
        store_result
            .as_ref()
            .map_or_else(|e| e.downcast_ref::<RestoreFailed>().is_some(), |()| true)
    }

    pub async fn require_set_password() -> impl Responder {
        debug!("require_set_password() called");

        let password_exists = PasswordService::password_exists();
        HttpResponse::Ok().json(!password_exists)
    }

    pub async fn validate_portal_token(
        body: String,
        api: web::Data<Self>,
        session: Session,
    ) -> impl Responder {
        debug!("validate_portal_token() called");

        // A validated portal token only allows setting the first password.
        // The endpoint needs no login, so it must not reach Keycloak or ODS
        // once that is done.
        if PasswordService::password_exists() {
            return HttpResponse::Conflict().body("password already set");
        }

        if let Err(e) = AuthorizationService::validate_token_and_claims(
            &api.single_sign_on,
            &api.service_client,
            &body,
        )
        .await
        {
            error!("validate_portal_token failed: {e:#}");
            if matches!(
                e.downcast_ref::<VerifyTokenError>(),
                Some(VerifyTokenError::ProviderUnavailable(_))
            ) {
                let reason = if is_timeout(&e) {
                    "Keycloak did not answer in time"
                } else {
                    "Keycloak is not reachable or sent no valid realm key"
                };
                return HttpResponse::ServiceUnavailable().body(reason);
            }
            if e.downcast_ref::<FleetIdUnavailable>().is_some() {
                let reason = if is_timeout(&e) {
                    "omnect-device-service did not answer in time"
                } else {
                    "the fleet id of the device cannot be read"
                };
                return HttpResponse::ServiceUnavailable().body(reason);
            }
            return HttpResponse::Unauthorized().finish();
        }

        if let Err(e) = session.insert("portal_validated", true) {
            error!("failed to insert portal_validated into session: {e}");
        }
        HttpResponse::Ok().finish()
    }

    pub async fn set_network_config(
        network_config: web::Json<NetworkConfigRequest>,
        api: web::Data<Self>,
    ) -> impl Responder {
        debug!("set_network_config() called");

        handle_service_result(
            NetworkConfigService::set_network_config(&api.service_client, &network_config).await,
            "set_network_config",
        )
    }

    pub async fn get_settings() -> impl Responder {
        debug!("get_settings() called");
        HttpResponse::Ok().json(SettingsService::get())
    }

    pub async fn update_settings(
        body: web::Json<omnect_ui_core::types::TimeoutSettings>,
    ) -> impl Responder {
        debug!("update_settings() called: {body:?}");
        handle_service_result(SettingsService::save(&body), "update_settings")
    }

    pub async fn ack_rollback() -> impl Responder {
        debug!("ack_rollback() called");
        handle_service_result(marker::NETWORK_ROLLBACK_OCCURRED.clear(), "ack_rollback")
    }

    pub async fn ack_factory_reset_result() -> impl Responder {
        debug!("ack_factory_reset_result() called");
        handle_service_result(
            marker::FACTORY_RESET_RESULT_ACKED.set(),
            "ack_factory_reset_result",
        )
    }

    pub async fn ack_update_validation() -> impl Responder {
        debug!("ack_update_validation() called");
        handle_service_result(
            marker::UPDATE_VALIDATION_ACKED.set(),
            "ack_update_validation",
        )
    }

    fn session_token(session: Session, signing_key: &SigningKey) -> HttpResponse {
        let token = match signing_key.create_token() {
            Ok(token) => token,
            Err(e) => {
                error!("failed to create token: {e:#}");
                return HttpResponse::InternalServerError().body("failed to create token");
            }
        };

        if session.insert("token", &token).is_err() {
            error!("failed to insert token into session");
            return HttpResponse::InternalServerError().body("failed to insert token into session");
        }

        HttpResponse::Ok()
            .content_type("text/plain; charset=utf-8")
            .body(token)
    }
}

// --- WiFi API handlers ---
// Stored as a separate web::Data resource to avoid changing the Api generic structure.

pub async fn wifi_available(wifi: web::Data<WifiService>) -> impl Responder {
    debug!("wifi_available() called");
    HttpResponse::Ok().json(wifi.availability().await)
}

macro_rules! wifi_client_or_404 {
    ($wifi:expr) => {
        match $wifi.client().await {
            Some(client) => client,
            None => return HttpResponse::NotFound().body("WiFi service unavailable"),
        }
    };
}

pub async fn wifi_scan(wifi: web::Data<WifiService>) -> impl Responder {
    debug!("wifi_scan() called");
    let client = wifi_client_or_404!(wifi);
    handle_service_result(client.scan().await.map(|_| ()), "wifi_scan")
}

pub async fn wifi_scan_results(wifi: web::Data<WifiService>) -> impl Responder {
    debug!("wifi_scan_results() called");
    let client = wifi_client_or_404!(wifi);
    match client.scan_results().await {
        Ok(results) => HttpResponse::Ok().json(&results),
        Err(e) => {
            error!("wifi_scan_results failed: {e:#}");
            service_error_response(&e)
        }
    }
}

pub async fn wifi_connect(
    body: web::Json<WifiConnectRequest>,
    wifi: web::Data<WifiService>,
) -> impl Responder {
    debug!("wifi_connect() called");
    let client = wifi_client_or_404!(wifi);
    handle_service_result(
        client.connect(body.into_inner()).await.map(|_| ()),
        "wifi_connect",
    )
}

pub async fn wifi_disconnect(wifi: web::Data<WifiService>) -> impl Responder {
    debug!("wifi_disconnect() called");
    let client = wifi_client_or_404!(wifi);
    handle_service_result(client.disconnect().await.map(|_| ()), "wifi_disconnect")
}

pub async fn wifi_status(wifi: web::Data<WifiService>) -> impl Responder {
    debug!("wifi_status() called");
    let client = wifi_client_or_404!(wifi);
    match client.status().await {
        Ok(status) => HttpResponse::Ok().json(&status),
        Err(e) => {
            error!("wifi_status failed: {e:#}");
            service_error_response(&e)
        }
    }
}

pub async fn wifi_saved_networks(wifi: web::Data<WifiService>) -> impl Responder {
    debug!("wifi_saved_networks() called");
    let client = wifi_client_or_404!(wifi);
    match client.saved_networks().await {
        Ok(networks) => HttpResponse::Ok().json(&networks),
        Err(e) => {
            error!("wifi_saved_networks failed: {e:#}");
            service_error_response(&e)
        }
    }
}

pub async fn wifi_forget_network(
    body: web::Json<WifiForgetRequest>,
    wifi: web::Data<WifiService>,
) -> impl Responder {
    debug!("wifi_forget_network() called");
    let client = wifi_client_or_404!(wifi);
    handle_service_result(
        client.forget_network(body.into_inner()).await.map(|_| ()),
        "wifi_forget_network",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        keycloak_client::MockSingleSignOnProvider,
        omnect_device_service_client::MockDeviceServiceClient,
        services::{marker::MarkerFile, network::tests::ROLLBACK_FILE_LOCK},
    };
    use actix_web::{body::to_bytes, http::StatusCode, test::TestRequest};
    use std::future::Future;

    type TestApi = Api<MockDeviceServiceClient, MockSingleSignOnProvider>;

    // A directory at the marker path makes both setting and clearing the marker fail
    async fn assert_ack_fails<F, R>(marker: &MarkerFile, ack: impl FnOnce() -> F, expected: &str)
    where
        F: Future<Output = R>,
        R: Responder,
    {
        let path = marker.path();
        // Remove what an earlier, stopped run may have left
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&path);
        std::fs::create_dir(&path).expect("failed to create dir at marker path");

        let response = ack()
            .await
            .respond_to(&TestRequest::default().to_http_request())
            .map_into_boxed_body();
        std::fs::remove_dir(&path).expect("failed to remove dir at marker path");

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body())
            .await
            .expect("failed to read body");
        let body = String::from_utf8(body.to_vec()).expect("body is not UTF-8");
        assert!(body.starts_with(expected), "{body}");
    }

    #[tokio::test]
    async fn ack_rollback_fails_when_marker_cannot_be_cleared() {
        let _lock = ROLLBACK_FILE_LOCK.lock().await;

        assert_ack_fails(
            &marker::NETWORK_ROLLBACK_OCCURRED,
            TestApi::ack_rollback,
            "failed to clear network rollback occurred marker: ",
        )
        .await;
    }

    #[tokio::test]
    async fn ack_factory_reset_result_fails_when_marker_cannot_be_set() {
        assert_ack_fails(
            &marker::FACTORY_RESET_RESULT_ACKED,
            TestApi::ack_factory_reset_result,
            "failed to set factory reset result acked marker: ",
        )
        .await;
    }

    #[tokio::test]
    async fn ack_update_validation_fails_when_marker_cannot_be_set() {
        assert_ack_fails(
            &marker::UPDATE_VALIDATION_ACKED,
            TestApi::ack_update_validation,
            "failed to set update validation acked marker: ",
        )
        .await;
    }

    #[tokio::test]
    #[expect(clippy::await_holding_lock)]
    async fn validate_portal_token_answers_early_when_password_exists() {
        use actix_session::SessionExt;

        let _lock = PasswordService::lock_for_test();
        PasswordService::store_or_update_password("some-password")
            .expect("failed to store password");
        // Mocks without expectations panic on any call
        let api = web::Data::new(TestApi {
            service_client: MockDeviceServiceClient::new(),
            single_sign_on: MockSingleSignOnProvider::new(),
        });
        let req = TestRequest::default().to_http_request();
        let session = req.get_session();

        let response = TestApi::validate_portal_token("token".to_string(), api, session.clone())
            .await
            .respond_to(&req);

        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            session
                .get::<bool>("portal_validated")
                .expect("failed to read session"),
            None
        );
    }

    mod token_rotation {
        use super::*;
        use crate::middleware::AuthMw;
        use actix_session::{SessionMiddleware, storage::CookieSessionStore};
        use actix_web::{
            App,
            cookie::{Cookie, Key},
            dev::{Service, ServiceResponse},
            test,
        };
        use base64::prelude::*;

        const PASSWORD: &str = "some-password";

        // actix's test service uses Rc internally, so the returned future cannot be Send.
        #[allow(clippy::future_not_send)]
        async fn create_service()
        -> impl Service<actix_http::Request, Response = ServiceResponse, Error = actix_web::Error>
        {
            let session_mw =
                SessionMiddleware::builder(CookieSessionStore::default(), Key::generate())
                    .cookie_secure(false)
                    .build();

            test::init_service(
                App::new()
                    .app_data(web::Data::new(TokenManager::new("test-secret-key!")))
                    .wrap(session_mw)
                    .route("/token/login", web::post().to(TestApi::token).wrap(AuthMw))
                    .route("/token/refresh", web::get().to(TestApi::token).wrap(AuthMw))
                    // Rotates after AuthMw has authenticated the request
                    .service(
                        web::resource("/token/refresh-during-rotation")
                            .route(web::get().to(TestApi::token))
                            .wrap_fn(|req, srv| {
                                req.app_data::<web::Data<TokenManager>>()
                                    .expect("no TokenManager")
                                    .rotate();
                                srv.call(req)
                            })
                            .wrap(AuthMw),
                    )
                    .route("/session", web::get().to(TestApi::session).wrap(AuthMw))
                    .route("/logout", web::post().to(TestApi::logout))
                    .route("/update-password", web::post().to(TestApi::update_password))
                    .route("/set-password", web::post().to(TestApi::set_password)),
            )
            .await
        }

        #[allow(clippy::future_not_send)]
        async fn login(
            app: &impl Service<
                actix_http::Request,
                Response = ServiceResponse,
                Error = actix_web::Error,
            >,
        ) -> (String, Cookie<'static>) {
            let credentials = BASE64_STANDARD.encode(format!(":{PASSWORD}"));
            let req = test::TestRequest::post()
                .uri("/token/login")
                .insert_header(("Authorization", format!("Basic {credentials}")))
                .to_request();
            let resp = test::call_service(app, req).await;
            assert_eq!(resp.status(), StatusCode::OK);

            let cookie = resp
                .response()
                .cookies()
                .next()
                .expect("login sets no session cookie")
                .into_owned();
            let token = String::from_utf8(test::read_body(resp).await.to_vec())
                .expect("token is not UTF-8");
            (token, cookie)
        }

        #[allow(clippy::future_not_send)]
        async fn refresh_status(
            app: &impl Service<
                actix_http::Request,
                Response = ServiceResponse,
                Error = actix_web::Error,
            >,
            token: &str,
        ) -> StatusCode {
            let req = test::TestRequest::get()
                .uri("/token/refresh")
                .insert_header(("Authorization", format!("Bearer {token}")))
                .to_request();
            test::call_service(app, req).await.status()
        }

        #[allow(clippy::future_not_send)]
        async fn logout_status(
            app: &impl Service<
                actix_http::Request,
                Response = ServiceResponse,
                Error = actix_web::Error,
            >,
            req: test::TestRequest,
        ) -> StatusCode {
            test::call_service(app, req.uri("/logout").to_request())
                .await
                .status()
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn logout_with_session_ends_issued_tokens() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, cookie) = login(&app).await;

            let status = logout_status(&app, test::TestRequest::post().cookie(cookie)).await;

            assert_eq!(status, StatusCode::OK);
            assert_eq!(refresh_status(&app, &token).await, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn session_check_fails_after_logout_elsewhere() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (_, cookie) = login(&app).await;
            let (other_token, _) = login(&app).await;
            let session_status = |cookie: Cookie<'static>| {
                let req = test::TestRequest::get()
                    .uri("/session")
                    .cookie(cookie)
                    .to_request();
                test::call_service(&app, req)
            };

            assert_eq!(
                session_status(cookie.clone()).await.status(),
                StatusCode::NO_CONTENT
            );
            let req = test::TestRequest::post()
                .insert_header(("Authorization", format!("Bearer {other_token}")));
            assert_eq!(logout_status(&app, req).await, StatusCode::OK);

            assert_eq!(
                session_status(cookie).await.status(),
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn logout_with_bearer_ends_issued_tokens() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, _) = login(&app).await;

            let req = test::TestRequest::post()
                .insert_header(("Authorization", format!("Bearer {token}")));
            assert_eq!(logout_status(&app, req).await, StatusCode::OK);

            assert_eq!(refresh_status(&app, &token).await, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn logout_without_valid_token_keeps_issued_tokens() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, _) = login(&app).await;
            let foreign_token = TokenManager::new("other-secret-key!")
                .signing_key()
                .create_token()
                .expect("failed to create token");

            assert_eq!(
                logout_status(&app, test::TestRequest::post()).await,
                StatusCode::OK
            );
            let req = test::TestRequest::post()
                .insert_header(("Authorization", format!("Bearer {foreign_token}")));
            assert_eq!(logout_status(&app, req).await, StatusCode::OK);

            assert_eq!(refresh_status(&app, &token).await, StatusCode::OK);
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn refresh_during_rotation_gives_no_valid_token() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, _) = login(&app).await;

            let req = test::TestRequest::get()
                .uri("/token/refresh-during-rotation")
                .insert_header(("Authorization", format!("Bearer {token}")))
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let new_token = String::from_utf8(test::read_body(resp).await.to_vec())
                .expect("token is not UTF-8");

            assert_eq!(
                refresh_status(&app, &new_token).await,
                StatusCode::UNAUTHORIZED
            );
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn update_password_ends_issued_tokens() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, _) = login(&app).await;

            let req = test::TestRequest::post()
                .uri("/update-password")
                .set_json(UpdatePasswordRequest {
                    current_password: PASSWORD.to_string(),
                    password: "new-password".to_string(),
                })
                .to_request();
            assert_eq!(test::call_service(&app, req).await.status(), StatusCode::OK);

            assert_eq!(refresh_status(&app, &token).await, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn update_password_with_wrong_current_password_keeps_issued_tokens() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, _) = login(&app).await;

            let req = test::TestRequest::post()
                .uri("/update-password")
                .set_json(UpdatePasswordRequest {
                    current_password: "wrong-password".to_string(),
                    password: "new-password".to_string(),
                })
                .to_request();
            assert_eq!(
                test::call_service(&app, req).await.status(),
                StatusCode::BAD_REQUEST
            );

            assert_eq!(refresh_status(&app, &token).await, StatusCode::OK);
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn failed_update_password_keeps_issued_tokens_if_nothing_changed() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, _) = login(&app).await;
            // A directory at the temp path makes the store fail before the rename
            let temp_path = AppConfig::get().paths.password_file.with_extension("tmp");
            // Remove what an earlier, stopped run may have left
            let _ = std::fs::remove_dir(&temp_path);
            std::fs::create_dir(&temp_path).expect("failed to create dir at temp path");

            let req = test::TestRequest::post()
                .uri("/update-password")
                .set_json(UpdatePasswordRequest {
                    current_password: PASSWORD.to_string(),
                    password: "new-password".to_string(),
                })
                .to_request();
            let status = test::call_service(&app, req).await.status();
            std::fs::remove_dir(&temp_path).expect("failed to remove dir at temp path");

            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(refresh_status(&app, &token).await, StatusCode::OK);
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn update_password_rejects_empty_password() {
            let _rollback_lock = ROLLBACK_FILE_LOCK.lock().await;
            let _lock = PasswordService::lock_for_test();
            PasswordService::store_or_update_password(PASSWORD).expect("failed to store password");
            let app = create_service().await;
            let (token, _) = login(&app).await;

            let req = test::TestRequest::post()
                .uri("/update-password")
                .set_json(UpdatePasswordRequest {
                    current_password: PASSWORD.to_string(),
                    password: String::new(),
                })
                .to_request();
            assert_eq!(
                test::call_service(&app, req).await.status(),
                StatusCode::BAD_REQUEST
            );

            assert!(PasswordService::validate_password(PASSWORD).is_ok());
            assert_eq!(refresh_status(&app, &token).await, StatusCode::OK);
        }

        #[tokio::test]
        #[expect(clippy::await_holding_lock)]
        async fn set_password_rejects_empty_password() {
            let _lock = PasswordService::lock_for_test();
            let _ = std::fs::remove_file(&AppConfig::get().paths.password_file);
            let app = create_service().await;

            let req = test::TestRequest::post()
                .uri("/set-password")
                .set_json(SetPasswordRequest {
                    password: String::new(),
                })
                .to_request();
            assert_eq!(
                test::call_service(&app, req).await.status(),
                StatusCode::BAD_REQUEST
            );

            assert!(!PasswordService::password_exists());
        }

        #[tokio::test]
        async fn only_a_failed_restore_counts_as_password_change() {
            let failed: Result<()> = Err(anyhow::anyhow!("failed to write password file"));
            let restore_failed: Result<()> = Err(anyhow::anyhow!(RestoreFailed(anyhow::anyhow!(
                "disk error"
            ))))
            .map_err(|e| e.context("store_or_update_password failed"));

            assert!(TestApi::password_may_have_changed(&Ok(())));
            assert!(!TestApi::password_may_have_changed(&failed));
            assert!(TestApi::password_may_have_changed(&restore_failed));
        }
    }
}
