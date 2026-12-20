use crate::{config::AppConfig, http_client::send_with_timeout};
use anyhow::{Context, Result};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
#[cfg(feature = "mock")]
use mockall::automock;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};
use trait_variant::make;

const REALM_INFO_TIMEOUT: Duration = Duration::from_secs(10);
/// Keycloak client of the UI, the same as in the OIDC config of the frontend.
const CLIENT_ID: &str = "omnect-ui";

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct TokenClaims {
    pub roles: Option<Vec<String>>,
    pub tenant_list: Option<Vec<String>>,
    pub fleet_list: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct RealmInfo {
    public_key: String,
}

#[derive(Debug)]
pub enum VerifyTokenError {
    /// The key to check the token could not be fetched from the identity provider
    ProviderUnavailable(anyhow::Error),
    InvalidToken(anyhow::Error),
}

impl fmt::Display for VerifyTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProviderUnavailable(_) => write!(f, "identity provider not reachable"),
            Self::InvalidToken(_) => write!(f, "token not valid"),
        }
    }
}

impl std::error::Error for VerifyTokenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ProviderUnavailable(e) | Self::InvalidToken(e) => Some(e.as_ref()),
        }
    }
}

#[make(Send + Sync)]
#[cfg_attr(feature = "mock", automock)]
pub trait SingleSignOnProvider {
    async fn verify_token(&self, token: &str) -> Result<TokenClaims, VerifyTokenError>;
}

#[derive(Clone)]
pub struct KeycloakProvider {
    client: Client,
    realm_url: String,
    timeout: Duration,
}

impl KeycloakProvider {
    pub fn new() -> Result<Self> {
        Self::with_url(AppConfig::get().keycloak.url.clone(), REALM_INFO_TIMEOUT)
    }

    fn with_url(realm_url: String, timeout: Duration) -> Result<Self> {
        let client = Client::builder()
            .build()
            .context("failed to create Keycloak HTTP client")?;
        Ok(Self {
            client,
            realm_url,
            timeout,
        })
    }

    pub fn create_frontend_config_file() -> Result<()> {
        use anyhow::Context;
        use std::io::Write;

        let mut config_file = std::fs::File::create(&AppConfig::get().paths.app_config_path)
            .context("failed to create frontend config file")?;

        config_file
            .write_all(
                format!(
                    "window.__APP_CONFIG__ = {{KEYCLOAK_URL:\"{}\"}};",
                    AppConfig::get().keycloak.url
                )
                .as_bytes(),
            )
            .context("failed to write frontend config file")
    }

    async fn realm_public_key(&self) -> Result<DecodingKey> {
        let body = send_with_timeout(
            self.client.get(&self.realm_url),
            "realm info request",
            "Keycloak",
            self.timeout,
        )
        .await?;
        let realm_info: RealmInfo =
            serde_json::from_str(&body).context("failed to parse realm info")?;

        decoding_key_from_keycloak(&realm_info.public_key)
    }
}

/// Parse base64-encoded SPKI public key (as returned by Keycloak's realm endpoint)
/// into a `DecodingKey` for JWT verification.
fn decoding_key_from_keycloak(base64_spki: &str) -> Result<DecodingKey> {
    let pem = format!("-----BEGIN PUBLIC KEY-----\n{base64_spki}\n-----END PUBLIC KEY-----");
    DecodingKey::from_rsa_pem(pem.as_bytes()).context("failed to parse public key from PEM")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Deserialize)]
struct AccessTokenClaims {
    /// Keycloak sets `Bearer` in an access token and `ID` in an ID token.
    typ: Option<String>,
    azp: Option<String>,
    aud: Option<Audience>,
    #[serde(flatten)]
    claims: TokenClaims,
}

impl AccessTokenClaims {
    /// `azp` names the client that got the token. `aud` may also list
    /// clients whose roles the user holds, so it counts only without `azp`.
    fn is_for(&self, client_id: &str) -> bool {
        match (&self.azp, &self.aud) {
            (Some(azp), _) => azp == client_id,
            (None, Some(Audience::Single(aud))) => aud == client_id,
            (None, Some(Audience::Multiple(auds))) => auds.iter().any(|aud| aud == client_id),
            (None, None) => false,
        }
    }
}

fn decode_claims(token: &str, pub_key: &DecodingKey, realm_url: &str) -> Result<TokenClaims> {
    let mut validation = Validation::new(Algorithm::RS256);
    // Keycloak sets `iss` to the realm URL. A configured URL may end with '/'.
    let issuer = realm_url.trim_end_matches('/');
    validation.set_issuer(&[issuer.to_string(), format!("{issuer}/")]);
    // `set_issuer` alone accepts a token without `iss`.
    validation.set_required_spec_claims(&["exp", "iss"]);
    // `aud` of a Keycloak access token often holds only other clients such as
    // `account`; `is_for` checks the client.
    validation.validate_aud = false;

    let token = decode::<AccessTokenClaims>(token, pub_key, &validation)?.claims;
    anyhow::ensure!(
        token.typ.as_deref() == Some("Bearer"),
        "token is not a Bearer access token"
    );
    anyhow::ensure!(token.is_for(CLIENT_ID), "token not issued for {CLIENT_ID}");
    Ok(token.claims)
}

impl SingleSignOnProvider for KeycloakProvider {
    async fn verify_token(&self, token: &str) -> Result<TokenClaims, VerifyTokenError> {
        let pub_key = self
            .realm_public_key()
            .await
            .map_err(VerifyTokenError::ProviderUnavailable)?;
        decode_claims(token, &pub_key, &self.realm_url).map_err(VerifyTokenError::InvalidToken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode, get_current_timestamp};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    // Pre-generated RSA 2048-bit test keypair (PKCS#8 private key PEM)
    const TEST_RSA_PRIVATE_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCIjz8B7+pqqH+s
nCUbTeL6w0HhGWh6g1LCN/S17wssScQEKlaTGrsefgp9eI7zDxyEZhzObGsLZvJs
xjh8/14b4+48V9Ml3i3O/G/osh2xvaxR02EIM4WbN7x48RmZ1+l2jdghHXt85GPg
AIeW4BESUH9+I9/MARC4FcP5b73vM7kSW1HUhf9Mz5BWmmFUEP6+9T+XmvTbnXRO
i3GKHjKIjRPVjTbzaiCZH41mITbn+DVkEuQgMG5dTnaETbIqw7VUd/uLFuTGjM0K
3jld/N816z2sf2zCDj6xlYn2f1tBxiYzRSG7Y7lcnYA0CyF2rduFCOYgnJP3egJR
ulqwOYkRAgMBAAECggEAC/mKuAXkp5ZvvrBBET5A1oY3gVCP8LlSESGkwezsrQUp
bQeU6KimCrAZBaRkHaSANsx4/3FyqBDulnMB2lUu2JGBzzUQ2Q/c8rsAabZvw+mq
4hCAAF77Ou+V5YGX4f2U1X5t+sZp8Rtadja5rRVoLdPVADfPXMVlpMzUzutZa4+b
4je9fxtyQg3Of3j0qIdFX1F6/4PsEdZ5q57NH6ALnc0fEqy79kFv+zcK7Fa3CBUC
eIrxpbsrlmF08fHwi6WXP3QqZyJSLKZOZbQlDO4oEJeC2sB9FB/ZQ12qTJZwM42g
IKW5iSbdOXEvVj5zd+/v/87rX8G9pYmSwF9/9+lr+QKBgQC9hZrwsJLdOcIV2ekA
msKcNHkjFT+TnOw8SaRRD8QGTkVK5uRcxlSdwkr2fRg/hxB2hhppcvE7guCqJEiS
T4/6409ui0Z9CLjEhgdyr7qNkA+wsmkSGxu+Zv8+GYq9skYwSJPEV1Uu9QSSE3N3
RXSQlzZz34OuZkhCoqmWDRLcCQKBgQC4dc90S+HVP9XMngx5WlfLStc9AAZN8Hkf
vMMOWdwNa3n0beh5d6FuNSZbyr5B5XBSM1GikL7ernAT9CKGcoHn0jvDFNdHh9Ew
/nhFjL7nLXUqCi5Tzy5ah3OBEUrBJFou49hLnfAFY1HHItWyXDyynY3K+fUz+lis
tD/dpfIWyQKBgGsrGMFP58xnM8PtdB9eY/u2hGV9R3UuQDubHOqlsqAqNG61f56i
nAiVbJRTipmpw3pyPI8yawzO5kHvwIXTrcQeM7V71kEv5GNksuN8UU5pjyXIzTdq
0tZpIZ45DUZVf/EfqUdWZxnlfU8o5pskUFTO3QDK/Ihq2COuHZ13CRoZAoGBAIlq
wsTZrwEF0EniSFqzcgox1A1OkmPHzQRWxF1RljytH6p3oqOy+qE2mT/y1zASNE4Y
iy13dapA+5/x1TKh5aMFHJ5lTUetp6s/N+xgQOvKEqnh8cdf5iFtHSA++JjQcxrR
hJY4r9Hjvs2CZv679j/+Xd6jvgcd7qeilJ2T/bj5AoGAaTtQ8d0wTs+ty5GnhjI4
Ga4yGQBr+NhnMmJWzwhhYc0iTdmmQcb4rlRkYCYtW3eeMl7gEJRMqvKz0CcEoCgY
I+Oo6yTIlciMS3T88tdHYaqaxUkTpAj37nYbGg2YwyPqJvymdC9aD/ocGSOm1Lu9
BpziQcYc5VtOHc9QJKFIn+g=
-----END PRIVATE KEY-----";

    // Base64-encoded SPKI public key matching the private key above.
    // This is the format Keycloak returns in the realm info `public_key` field.
    const TEST_KEYCLOAK_PUBLIC_KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMII\
BCgKCAQEAiI8/Ae/qaqh/rJwlG03i+sNB4RloeoNSwjf0te8LLEnEBCpWkxq7Hn4KfXiO8w8chG\
Yczmxr C2bybMY4fP9eG+PuPFfTJd4tzvxv6LIdsb2sUdNhCDOFmze8ePEZmdfpdo3YIR17fORj4\
ACHluARElB/fiPfzAEQuBXD+W+97zO5EltR1IX/TM+QVpphVBD+vvU/l5r02510Totxih4yiI0T1\
Y0282ogmR+NZiE25/g1ZBLkIDBuXU52hE2yKsO1VHf7ixbkxozNCt45XfzfNes9rH9swg4+sZWJ\
9n9bQcYmM0Uhu2O5XJ2ANAshdq3bhQjmIJyT93oCUbpasDmJEQIDAQAB";

    const TOKEN_EXPIRE_HOURS: u64 = 2;

    const TEST_REALM_URL: &str = "http://127.0.0.1:8080/realms/test";

    // Wrap TokenClaims with standard JWT fields
    #[derive(Serialize)]
    struct FullClaims<'a> {
        iat: u64,
        exp: u64,
        #[serde(flatten)]
        standard: &'a serde_json::Value,
        #[serde(flatten)]
        inner: &'a TokenClaims,
    }

    fn test_claims() -> TokenClaims {
        TokenClaims {
            roles: Some(vec!["FleetAdministrator".to_string()]),
            tenant_list: Some(vec!["cp".to_string()]),
            fleet_list: None,
        }
    }

    /// Claims Keycloak sets in an access token of the UI client.
    fn keycloak_claims(issuer: &str) -> serde_json::Value {
        serde_json::json!({ "iss": issuer, "typ": "Bearer", "azp": CLIENT_ID, "aud": "account" })
    }

    fn sign_test_token(claims: &TokenClaims, standard: &serde_json::Value) -> String {
        let key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_KEY_PEM.as_bytes())
            .expect("test private key should parse");

        let iat = get_current_timestamp();
        let exp = iat + TOKEN_EXPIRE_HOURS * 3600;

        let full = FullClaims {
            iat,
            exp,
            standard,
            inner: claims,
        };

        encode(&Header::new(Algorithm::RS256), &full, &key).expect("encoding should succeed")
    }

    fn decode_test_token(standard: &serde_json::Value, realm_url: &str) -> Result<TokenClaims> {
        let token = sign_test_token(&test_claims(), standard);
        let pub_key =
            decoding_key_from_keycloak(TEST_KEYCLOAK_PUBLIC_KEY).expect("key should parse");
        decode_claims(&token, &pub_key, realm_url)
    }

    #[test]
    fn keycloak_key_format_parses_successfully() {
        let result = decoding_key_from_keycloak(TEST_KEYCLOAK_PUBLIC_KEY);
        assert!(result.is_ok(), "should parse Keycloak SPKI base64 key");
    }

    #[test]
    fn sign_and_verify_with_keycloak_key_format() {
        let decoded = decode_test_token(&keycloak_claims(TEST_REALM_URL), TEST_REALM_URL);
        assert!(decoded.is_ok(), "signature verification should succeed");

        let decoded_claims = decoded.unwrap();
        assert_eq!(
            decoded_claims.roles.as_deref(),
            Some(["FleetAdministrator".to_string()].as_slice())
        );
        assert_eq!(
            decoded_claims.tenant_list.as_deref(),
            Some(["cp".to_string()].as_slice())
        );
    }

    #[test]
    fn token_with_wrong_issuer_fails() {
        let result = decode_test_token(
            &keycloak_claims("http://127.0.0.1:8080/realms/other"),
            TEST_REALM_URL,
        );
        assert!(result.is_err(), "token of another realm should be rejected");
    }

    #[test]
    fn token_without_issuer_fails() {
        let result = decode_test_token(
            &serde_json::json!({ "typ": "Bearer", "azp": CLIENT_ID }),
            TEST_REALM_URL,
        );
        assert!(result.is_err(), "token without iss should be rejected");
    }

    #[test]
    fn realm_url_with_trailing_slash_accepts_token() {
        let result = decode_test_token(
            &keycloak_claims(TEST_REALM_URL),
            &format!("{TEST_REALM_URL}/"),
        );
        assert!(result.is_ok(), "unexpected error: {result:?}");
    }

    #[test]
    fn token_of_another_client_fails() {
        let result = decode_test_token(
            &serde_json::json!({ "iss": TEST_REALM_URL, "typ": "Bearer", "azp": "other", "aud": ["account"] }),
            TEST_REALM_URL,
        );
        assert!(
            result.is_err(),
            "token of another client should be rejected"
        );
    }

    #[test]
    fn token_of_another_client_with_ui_audience_fails() {
        let result = decode_test_token(
            &serde_json::json!({ "iss": TEST_REALM_URL, "typ": "Bearer", "azp": "other", "aud": [CLIENT_ID] }),
            TEST_REALM_URL,
        );
        assert!(
            result.is_err(),
            "token of another client should be rejected"
        );
    }

    #[test]
    fn token_without_client_fails() {
        let result = decode_test_token(
            &serde_json::json!({ "iss": TEST_REALM_URL, "typ": "Bearer" }),
            TEST_REALM_URL,
        );
        assert!(
            result.is_err(),
            "token without azp and aud should be rejected"
        );
    }

    #[test]
    fn token_with_client_in_audience_succeeds() {
        let result = decode_test_token(
            &serde_json::json!({ "iss": TEST_REALM_URL, "typ": "Bearer", "aud": ["account", CLIENT_ID] }),
            TEST_REALM_URL,
        );
        assert!(result.is_ok(), "unexpected error: {result:?}");
    }

    #[test]
    fn token_with_client_as_single_audience_succeeds() {
        let result = decode_test_token(
            &serde_json::json!({ "iss": TEST_REALM_URL, "typ": "Bearer", "aud": CLIENT_ID }),
            TEST_REALM_URL,
        );
        assert!(result.is_ok(), "unexpected error: {result:?}");
    }

    #[test]
    fn id_token_fails() {
        let mut claims = keycloak_claims(TEST_REALM_URL);
        claims["typ"] = "ID".into();
        let result = decode_test_token(&claims, TEST_REALM_URL);
        assert!(result.is_err(), "ID token should be rejected");
    }

    #[test]
    fn token_without_type_fails() {
        let mut claims = keycloak_claims(TEST_REALM_URL);
        claims.as_object_mut().unwrap().remove("typ");
        let result = decode_test_token(&claims, TEST_REALM_URL);
        assert!(result.is_err(), "token without typ should be rejected");
    }

    #[test]
    fn invalid_key_fails() {
        let result = decoding_key_from_keycloak("not-valid-base64-key!!!");
        assert!(result.is_err());
    }

    const SHORT_TIMEOUT: Duration = Duration::from_millis(500);

    /// Serves `response` to every connection; `None` accepts and never answers.
    async fn serve(response: Option<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind listener");
        let url = format!("http://{}/realms/test", listener.local_addr().unwrap());

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let response = response.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    match response {
                        Some(response) => {
                            let _ = stream.write_all(response.as_bytes()).await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                });
            }
        });

        url
    }

    fn http_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn realm_info_response() -> String {
        let body = serde_json::json!({ "public_key": TEST_KEYCLOAK_PUBLIC_KEY }).to_string();
        http_response("200 OK", &body)
    }

    async fn verify(url: String, token: &str) -> Result<TokenClaims, VerifyTokenError> {
        KeycloakProvider::with_url(url, SHORT_TIMEOUT)
            .expect("client should build")
            .verify_token(token)
            .await
    }

    fn assert_unavailable(result: Result<TokenClaims, VerifyTokenError>, expected: &str) {
        match result {
            Err(e @ VerifyTokenError::ProviderUnavailable(_)) => {
                let text = format!("{:#}", anyhow::Error::from(e));
                assert!(text.contains(expected), "unexpected error: {text}");
            }
            other => panic!("expected ProviderUnavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn verify_token_succeeds_with_realm_key() {
        let claims = test_claims();
        let url = serve(Some(realm_info_response())).await;
        let token = sign_test_token(&claims, &keycloak_claims(&url));

        let verified = verify(url, &token).await.expect("token should be valid");
        assert_eq!(verified.tenant_list, claims.tenant_list);
    }

    #[tokio::test]
    async fn verify_token_with_invalid_token_is_invalid_token() {
        let url = serve(Some(realm_info_response())).await;

        let result = verify(url, "not-a-jwt").await;
        assert!(
            matches!(result, Err(VerifyTokenError::InvalidToken(_))),
            "expected InvalidToken, got {result:?}"
        );
    }

    #[tokio::test]
    async fn verify_token_without_answer_is_unavailable() {
        let url = serve(None).await;

        let result = verify(url, "token").await;
        assert_unavailable(result, "Keycloak did not answer within");
    }

    #[tokio::test]
    async fn verify_token_with_refused_connection_is_unavailable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/realms/test", listener.local_addr().unwrap());
        drop(listener);

        let result = verify(url, "token").await;
        assert_unavailable(result, "failed to send realm info request");
    }

    #[tokio::test]
    async fn verify_token_with_unknown_realm_is_unavailable() {
        let url = serve(Some(http_response("404 Not Found", "Realm does not exist"))).await;

        let result = verify(url, "token").await;
        assert_unavailable(result, "status 404");
    }

    #[tokio::test]
    async fn verify_token_with_html_answer_is_unavailable() {
        let url = serve(Some(http_response("200 OK", "<html></html>"))).await;

        let result = verify(url, "token").await;
        assert_unavailable(result, "failed to parse realm info");
    }

    #[tokio::test]
    async fn verify_token_with_invalid_realm_key_is_unavailable() {
        let body = serde_json::json!({ "public_key": "not-a-key" }).to_string();
        let url = serve(Some(http_response("200 OK", &body))).await;

        let result = verify(url, "token").await;
        assert_unavailable(result, "failed to parse public key");
    }
}
