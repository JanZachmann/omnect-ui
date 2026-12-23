use crate::services::{
    firmware::FirmwareTooLarge,
    network::{ChangeInProgress, PendingRollback},
};
use actix_web::HttpResponse;
use anyhow::{Context, Result, ensure};
use log::error;
use reqwest::{Client, RequestBuilder, Response};
use std::{path::Path, time::Duration};

/// Create a Unix socket client for local service communication
///
/// Accepts either a raw path or a URI with `unix://` scheme.
///
/// # Arguments
/// * `socket_path` - Path to the Unix socket (with or without `unix://` prefix)
///
/// # Examples
/// ```no_run
/// use omnect_ui::http_client::unix_socket_client;
///
/// // Raw path
/// let client = unix_socket_client("/socket/api.sock")
///     .expect("failed to create client");
///
/// // URI with unix:// scheme
/// let client = unix_socket_client("unix:///socket/api.sock")
///     .expect("failed to create client");
/// ```
pub fn unix_socket_client(socket_path: &str) -> Result<Client> {
    let socket_path = Path::new(socket_path.strip_prefix("unix://").unwrap_or(socket_path));

    // Verify the socket path exists
    ensure!(
        socket_path
            .try_exists()
            .context("failed to check if socket path exists")?,
        "failed since socket path does not exist: {}",
        socket_path.display()
    );

    Client::builder()
        .unix_socket(socket_path)
        .build()
        .context("failed to create Unix socket HTTP client")
}

/// Trait for converting service results into HTTP responses
pub trait ServiceResultResponse {
    fn into_response(self) -> HttpResponse;
}

impl ServiceResultResponse for () {
    fn into_response(self) -> HttpResponse {
        HttpResponse::Ok().finish()
    }
}

impl ServiceResultResponse for String {
    fn into_response(self) -> HttpResponse {
        HttpResponse::Ok().body(self)
    }
}

impl ServiceResultResponse for crate::services::network::SetNetworkConfigResponse {
    fn into_response(self) -> HttpResponse {
        match serde_json::to_string(&self) {
            Ok(json) => HttpResponse::Ok()
                .content_type("application/json")
                .body(json),
            Err(e) => {
                error!("failed to serialize SetNetworkConfigResponse: {e:#}");
                HttpResponse::InternalServerError().body("failed to serialize response")
            }
        }
    }
}

/// Handle Result and extracting convert data to Response
///
/// This is a common utility for processing Results and transform to HTTP responses.
/// It ensures the Result status is successful and and puts data or the error in a corresponding Response.
///
/// # Arguments
/// * `result` - The Result to handle
/// * `operation` - Context message describing the operation
///
/// # Returns
/// * `HttpResponse` - The `ServiceResultResponse`, `HttpResponse::GatewayTimeout` if a request to a
///   local service timed out, `HttpResponse::PayloadTooLarge` if a firmware upload is above its
///   limit, otherwise `HttpResponse::InternalServerError`
pub fn handle_service_result<T>(result: Result<T>, operation: &str) -> HttpResponse
where
    T: ServiceResultResponse,
{
    match result {
        Ok(data) => data.into_response(),
        Err(e) => {
            error!("{operation} failed: {e:#}");
            service_error_response(&e)
        }
    }
}

#[must_use]
pub fn service_error_response(e: &anyhow::Error) -> HttpResponse {
    if e.is::<PendingRollback>() || e.is::<ChangeInProgress>() {
        HttpResponse::Conflict().body(e.to_string())
    } else if e.is::<FirmwareTooLarge>() {
        HttpResponse::PayloadTooLarge().body(e.to_string())
    } else if is_timeout(e) {
        HttpResponse::GatewayTimeout().body(e.to_string())
    } else {
        HttpResponse::InternalServerError().body(e.to_string())
    }
}

/// Returns true if the error was caused by a request timeout
#[must_use]
pub fn is_timeout(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
    })
}

/// Send a request to a local service and return the response body
///
/// A timeout error gets the outermost context "`service` did not answer within N s", so the
/// error text that the API returns names the service and the timeout.
pub async fn send_with_timeout(
    request: RequestBuilder,
    description: &str,
    service: &str,
    timeout: Duration,
) -> Result<String> {
    let result = async {
        let res = request
            .timeout(timeout)
            .send()
            .await
            .context(format!("failed to send {description}"))?;

        handle_http_response(res, description).await
    }
    .await;

    result.map_err(|e| {
        if is_timeout(&e) {
            e.context(format!(
                "{service} did not answer within {} s",
                timeout.as_secs()
            ))
        } else {
            e
        }
    })
}

/// Handle HTTP response by checking status and extracting body
///
/// This is a common utility for processing HTTP responses.
/// It ensures the response status is successful and extracts the body text.
///
/// # Arguments
/// * `res` - The HTTP response to handle
/// * `context_msg` - Context message describing the request (e.g., "certificate request")
///
/// # Returns
/// * `Ok(String)` - The response body if the status is successful
/// * `Err` - If the status is not successful or reading the body fails
pub async fn handle_http_response(res: Response, context_msg: &str) -> Result<String> {
    let status = res.status();
    let body = res.text().await.context("failed to read response body")?;

    ensure!(
        status.is_success(),
        "{context_msg} failed with status {status} and body: {body}"
    );

    Ok(body)
}

/// Unix socket that accepts connections and never answers
#[cfg(test)]
pub mod silent_socket {
    use std::path::PathBuf;
    use tempfile::TempDir;
    use tokio::net::UnixListener;

    /// Returns the directory that holds the socket (keep it alive) and the socket path
    #[must_use]
    pub fn bind() -> (TempDir, PathBuf) {
        let dir = TempDir::new().expect("failed to create temp dir");
        let path = dir.path().join("silent.sock");
        let listener = UnixListener::bind(&path).expect("failed to bind socket");

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // keep the connection open without answering
                tokio::spawn(async move {
                    let _stream = stream;
                    std::future::pending::<()>().await;
                });
            }
        });

        (dir, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{body::to_bytes, http::StatusCode};

    #[tokio::test]
    async fn pending_rollback_is_a_conflict() {
        for pending in [PendingRollback::Waiting, PendingRollback::Started] {
            let body = pending.to_string();
            let response = service_error_response(&pending.into());

            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(to_bytes(response.into_body()).await.unwrap(), body);
        }
    }

    #[tokio::test]
    async fn change_in_progress_is_a_conflict() {
        let response = service_error_response(&ChangeInProgress.into());

        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            to_bytes(response.into_body()).await.unwrap(),
            ChangeInProgress.to_string()
        );
    }

    #[tokio::test]
    async fn firmware_too_large_is_payload_too_large() {
        let error = FirmwareTooLarge { limit: 1024 * 1024 };
        let body = error.to_string();
        let response = service_error_response(&error.into());

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(to_bytes(response.into_body()).await.unwrap(), body);
    }

    #[test]
    fn other_error_is_an_internal_server_error() {
        let response = service_error_response(&anyhow::anyhow!("failed"));

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn test_unix_socket_client_rejects_nonexistent_path() {
        let socket_path = "/tmp/nonexistent-test.sock";
        let result = unix_socket_client(socket_path);
        // Should fail because the socket doesn't exist
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("socket path does not exist")
        );
    }

    #[test]
    fn test_unix_socket_client_rejects_nonexistent_unix_uri() {
        let socket_path = "unix:///tmp/nonexistent-workload.sock";
        let result = unix_socket_client(socket_path);
        // Should strip unix:// prefix and then fail because socket doesn't exist
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("socket path does not exist")
        );
    }
}
