use crate::{
    config::AppConfig,
    services::auth::{SigningKey, TokenManager},
};
use actix_web::{HttpResponse, Responder, web};
use actix_ws::{CloseCode, CloseReason, Message};
use anyhow::Result;
use futures_util::StreamExt;
use log::{debug, error, warn};
use omnect_ui_core::types::WebSocketChannel;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

#[derive(Deserialize, Serialize, Debug)]
pub struct PublishPayload {
    pub channel: WebSocketChannel,
    pub data: Value,
}

#[allow(clippy::future_not_send, clippy::unused_async)]
pub async fn ws_route(
    req: actix_web::HttpRequest,
    stream: web::Payload,
    tx: web::Data<broadcast::Sender<String>>,
    token_manager: web::Data<TokenManager>,
    signing_key: web::ReqData<SigningKey>,
) -> Result<actix_web::HttpResponse, actix_web::Error> {
    let peer = req.peer_addr();
    debug!("WebSocket connection attempt from {peer:?}");

    let (response, mut session, mut msg_stream) = actix_ws::handle(&req, stream)?;

    let mut rx = tx.subscribe();
    let signing_key = signing_key.into_inner();

    actix_web::rt::spawn(async move {
        debug!("WebSocket session started for {peer:?}");
        // Compares with the key that authenticated the upgrade, so a rotation
        // since then also closes the socket
        let rotation = token_manager.wait_for_rotation(&signing_key);
        tokio::pin!(rotation);
        loop {
            // Checked first, so no update is sent after the rotation
            tokio::select! {
                biased;

                () = &mut rotation => {
                    debug!("Signing key changed, closing WebSocket for {peer:?}");
                    let reason = CloseReason {
                        code: CloseCode::Policy,
                        description: Some("session ended".into()),
                    };
                    let _ = session.close(Some(reason)).await;
                    break;
                }

                res = msg_stream.next() => {
                    match res {
                        Some(Ok(Message::Ping(bytes))) => {
                            if session.pong(&bytes).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Close(reason))) => {
                            debug!("WebSocket closed by client {peer:?}: {reason:?}");
                            let _ = session.close(reason).await;
                            break;
                        }
                        Some(Ok(_)) => {} // ignore text/binary
                        Some(Err(e)) => {
                            error!("WebSocket protocol error for {peer:?}: {e}");
                            break;
                        }
                        None => {
                            debug!("WebSocket stream ended for {peer:?}");
                            break;
                        }
                    }
                }

                res = rx.recv() => {
                    match res {
                        Ok(msg) => {
                            debug!("Forwarding broadcast message to {peer:?}: {msg}");
                            if session.text(msg).await.is_err() {
                                debug!("Failed to send message to {peer:?}, closing");
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!("WebSocket receiver for {peer:?} lagged by {n} messages");
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            debug!("Broadcast channel closed, ending WebSocket for {peer:?}");
                            break;
                        }
                    }
                }
            }
        }
        debug!("WebSocket session ended for {peer:?}");
    });

    Ok(response)
}

#[allow(clippy::future_not_send, clippy::unused_async)]
pub async fn internal_publish(
    req: actix_web::HttpRequest,
    body: web::Bytes,
    tx: web::Data<broadcast::Sender<String>>,
) -> impl Responder {
    let config = AppConfig::get();
    let api_key = req.headers().get("X-API-Key").and_then(|h| h.to_str().ok());

    debug!("internal_publish called from {:?}", req.peer_addr());

    if api_key != Some(&config.publish.api_key) {
        warn!("Unauthorized publish attempt from {:?}", req.peer_addr());
        return HttpResponse::Unauthorized().finish();
    }

    let body_str = match std::str::from_utf8(&body) {
        Ok(s) => s,
        Err(e) => {
            error!("Invalid UTF-8 in publish body: {e}");
            return HttpResponse::BadRequest().finish();
        }
    };

    let json_value: Value = match serde_json::from_str(body_str) {
        Ok(v) => v,
        Err(e) => {
            error!("Invalid JSON in publish body: {e}. Body: {body_str}");
            return HttpResponse::BadRequest().finish();
        }
    };

    let payload = match serde_json::from_value::<PublishPayload>(json_value) {
        Ok(p) => p,
        Err(e) => {
            warn!("Invalid publish payload structure: {e}. Body: {body_str}");
            return HttpResponse::BadRequest().finish();
        }
    };

    if let Ok(json_str) = serde_json::to_string(&payload) {
        debug!("Broadcasting payload for channel: {:?}", payload.channel);
        let _ = tx.send(json_str);
    }

    HttpResponse::Ok().finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::AuthMw;
    use actix_http::BoxedPayloadStream;
    use actix_web::{
        App,
        body::{BoxBody, MessageBody},
        dev::{Service, ServiceResponse},
        test,
    };
    use std::{pin::Pin, time::Duration};

    const TIMEOUT: Duration = Duration::from_secs(5);
    const CHANNEL_CAPACITY: usize = 16;
    const SECRET: &str = "test-secret-key!";

    // actix's test service uses Rc internally, so the returned future cannot be Send.
    #[allow(clippy::future_not_send)]
    async fn create_service(
        token_manager: TokenManager,
        tx: broadcast::Sender<String>,
    ) -> impl Service<actix_http::Request, Response = ServiceResponse, Error = actix_web::Error>
    {
        test::init_service(
            App::new()
                .app_data(web::Data::new(token_manager))
                .app_data(web::Data::new(tx))
                .route("/ws", web::get().to(ws_route).wrap(AuthMw))
                // Rotates after AuthMw has authenticated the request
                .service(
                    web::resource("/ws-during-rotation")
                        .route(web::get().to(ws_route))
                        .wrap_fn(|req, srv| {
                            req.app_data::<web::Data<TokenManager>>()
                                .expect("no TokenManager")
                                .rotate();
                            srv.call(req)
                        })
                        .wrap(AuthMw),
                ),
        )
        .await
    }

    fn upgrade_request(uri: &str, token: &str) -> actix_http::Request {
        let req = test::TestRequest::get()
            .uri(uri)
            .insert_header(("Upgrade", "websocket"))
            .insert_header(("Connection", "Upgrade"))
            .insert_header(("Sec-WebSocket-Version", "13"))
            .insert_header(("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="))
            .insert_header(("Authorization", format!("Bearer {token}")))
            .to_request();
        // An empty payload would end the session at once, like a client that went away
        let open: BoxedPayloadStream = Box::pin(futures_util::stream::pending());
        req.replace_payload(open.into()).0
    }

    fn policy_close_frame() -> Vec<u8> {
        let mut payload = u16::from(CloseCode::Policy).to_be_bytes().to_vec();
        payload.extend_from_slice(b"session ended");
        let mut frame = vec![0x88, u8::try_from(payload.len()).unwrap()];
        frame.extend(payload);
        frame
    }

    #[allow(clippy::future_not_send)]
    async fn read_until_closed(resp: ServiceResponse) -> Vec<u8> {
        tokio::time::timeout(TIMEOUT, test::read_body(resp))
            .await
            .expect("socket was not closed")
            .to_vec()
    }

    #[actix_web::test]
    async fn rotation_closes_open_socket_without_further_updates() {
        let token_manager = TokenManager::new(SECRET);
        let (tx, _rx) = broadcast::channel(CHANNEL_CAPACITY);
        let app = create_service(token_manager.clone(), tx.clone()).await;
        let token = token_manager.signing_key().create_token().unwrap();

        let resp = test::call_service(&app, upgrade_request("/ws", &token)).await;
        assert_eq!(resp.status(), actix_http::StatusCode::SWITCHING_PROTOCOLS);

        tx.send("update after rotation".into()).unwrap();
        token_manager.rotate();

        assert_eq!(read_until_closed(resp).await, policy_close_frame());
    }

    #[actix_web::test]
    async fn rotation_before_upgrade_closes_socket() {
        let token_manager = TokenManager::new(SECRET);
        let (tx, _rx) = broadcast::channel(CHANNEL_CAPACITY);
        let app = create_service(token_manager.clone(), tx).await;
        let token = token_manager.signing_key().create_token().unwrap();

        let resp = test::call_service(&app, upgrade_request("/ws-during-rotation", &token)).await;
        assert_eq!(resp.status(), actix_http::StatusCode::SWITCHING_PROTOCOLS);

        assert_eq!(read_until_closed(resp).await, policy_close_frame());
    }

    #[actix_web::test]
    async fn socket_forwards_updates_without_rotation() {
        let token_manager = TokenManager::new(SECRET);
        let (tx, _rx) = broadcast::channel(CHANNEL_CAPACITY);
        let app = create_service(token_manager.clone(), tx.clone()).await;
        let token = token_manager.signing_key().create_token().unwrap();

        let resp = test::call_service(&app, upgrade_request("/ws", &token)).await;
        assert_eq!(resp.status(), actix_http::StatusCode::SWITCHING_PROTOCOLS);
        tx.send("update".into()).unwrap();

        let mut body: Pin<Box<BoxBody>> = Box::pin(resp.into_body());
        let chunk = tokio::time::timeout(
            TIMEOUT,
            std::future::poll_fn(|cx| body.as_mut().poll_next(cx)),
        )
        .await
        .expect("no update was sent")
        .expect("socket was closed")
        .unwrap();
        assert_eq!(&chunk[..], b"\x81\x06update");
    }
}
