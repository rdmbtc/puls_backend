use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Extension, Query, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use socketioxide::SocketIo;
use socketioxide::extract::{Data, SocketRef};
use socketioxide::layer::SocketIoLayer;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tracing::{info, warn};

use crate::state::{AppState, epoch_ms, events};

const DENYLIST: &[&str] = &[
    "wallet_id",
    "walletId",
    "entity_secret",
    "entitySecret",
    "api_key",
    "apiKey",
    "key_hash",
    "keyHash",
    "private_key",
    "privateKey",
    "seed",
    "mnemonic",
    "password",
    "token",
    "fcm_token",
    "fcmToken",
];

fn whitelist_for(event: &str) -> Option<&'static [&'static str]> {
    match event {
        events::TRADE_CREATED | events::TRADE_COMPLETE => Some(&[
            "id",
            "user_id",
            "market_id",
            "side",
            "state",
            "usdc_amount",
            "entry_price",
            "question",
            "tx_hash",
            "created_at",
        ]),
        events::TRADE_FAILED => {
            Some(&["id", "user_id", "market_id", "side", "state", "created_at"])
        }
        events::MARKET_CREATED => Some(&[
            "slug",
            "contract_address",
            "deadline",
            "resolved",
            "outcome",
            "title",
            "description",
            "category",
            "is_user_created",
            "created_by_agent",
        ]),
        events::MARKET_ACTIVATED => Some(&[
            "slug",
            "contract_address",
            "deadline",
            "resolved",
            "outcome",
            "title",
            "description",
            "category",
        ]),
        events::MARKET_RESOLVED => Some(&["slug", "outcome", "contract_address"]),
        events::MARKET_ARCHIVED => Some(&["slug"]),
        events::WALLET_CREATED => Some(&["user_id", "address", "last_balance"]),
        events::WALLET_BALANCE_CHANGED => Some(&["userId", "address", "balance"]),
        events::SIGNAL_PUBLISHED => Some(&[
            "id",
            "creator_user_id",
            "title",
            "market_slug",
            "market_question",
            "stance",
            "confidence",
            "edge_bps",
            "horizon",
            "teaser",
            "price_usdc",
            "onchain_tx",
            "published_at",
        ]),
        events::SIGNAL_ARCHIVED => Some(&["id"]),
        events::ORDER_LIMIT_PLACED => Some(&[
            "id",
            "user_id",
            "market_id",
            "slug",
            "side",
            "type",
            "usdc_amount",
            "shares",
            "target_price",
            "status",
        ]),
        events::ORDER_LIMIT_FILLED => Some(&["id", "txHash"]),
        events::ORDER_LIMIT_CANCELLED => Some(&["id"]),
        events::COMMENT_CREATED => Some(&[
            "id",
            "user_id",
            "target_type",
            "target_id",
            "body",
            "parent_id",
            "created_at",
        ]),
        events::BLOG_PUBLISHED => Some(&[
            "id",
            "author_user_id",
            "title",
            "excerpt",
            "kind",
            "tags",
            "published_at",
        ]),
        events::NOTIFICATION_CREATED => {
            Some(&["user_id", "title", "message", "type", "created_at"])
        }
        _ => None,
    }
}

/// Port of `sanitize(event, payload)` in `lib/socketio.js`.
pub fn sanitize_payload(event: &str, payload: &Value) -> Value {
    let Some(obj) = payload.as_object() else {
        return payload.clone();
    };
    let mut out = Map::new();
    if let Some(allow) = whitelist_for(event) {
        for &k in allow {
            if let Some(v) = obj.get(k) {
                out.insert(k.to_string(), v.clone());
            }
        }
    } else {
        let deny: HashSet<&str> = DENYLIST.iter().copied().collect();
        for (k, v) in obj {
            if !deny.contains(k.as_str()) {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// Initialize Socket.IO v4 layer (`socketioxide`) and spawn background broadcaster from `event_tx`.
pub fn init_socket_io(app_state: Arc<AppState>) -> SocketIoLayer {
    let (layer, io) = SocketIo::builder()
        .ping_interval(Duration::from_secs(25))
        .ping_timeout(Duration::from_secs(30))
        .build_layer();

    *app_state
        .socket_io
        .write()
        .expect("socket_io rwlock poisoned") = Some(io.clone());

    let app_for_ns = Arc::clone(&app_state);
    io.ns("/", move |socket: SocketRef| {
        let app_for_evt = Arc::clone(&app_for_ns);
        async move {
            socket.on(
                "subscribe:user",
                move |socket: SocketRef, Data::<String>(user_id)| {
                    let app_inner = Arc::clone(&app_for_evt);
                    async move {
                        if user_id.is_empty() || user_id.len() >= 200 {
                            return;
                        }
                        let hdrs = &socket.req_parts().headers;
                        if let Ok(authed) =
                            crate::auth::authenticate_user(&app_inner, hdrs, None, None, None, None)
                                .await
                            && authed.user_id == user_id
                        {
                            socket.join(format!("user:{user_id}"));
                        } else {
                            warn!("[socket.io] rejected unverified room subscribe for {user_id}");
                        }
                    }
                },
            );
        }
    });

    let mut rx = app_state.event_tx.subscribe();
    tokio::spawn(async move {
        while let Ok(evt) = rx.recv().await {
            let safe = sanitize_payload(evt.event, &evt.payload);
            let _ = io.emit(evt.event, &safe).await;
            let envelope = json!({
                "type": evt.event,
                "payload": safe,
                "ts": epoch_ms(),
            });
            let _ = io.emit("puls:event", &envelope).await;
        }
    });

    info!("[socket.io] initialized socketioxide v4 layer");
    layer
}

#[derive(Deserialize, Default)]
pub struct SseQuery {
    #[serde(rename = "marketId")]
    pub market_id: Option<String>,
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/", get(root_ws_handler))
        .route("/ws", get(raw_ws_handler))
        .route("/api/trade/stream", get(trade_stream_sse))
        .route("/api/stream", get(trade_stream_sse))
        .route("/stream", get(trade_stream_sse))
}

async fn root_ws_handler(
    Extension(state): Extension<Arc<AppState>>,
    req: axum::extract::Request,
) -> axum::response::Response {
    let is_ws = req
        .headers()
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if is_ws {
        let (mut parts, _) = req.into_parts();
        if let Ok(ws) =
            <WebSocketUpgrade as axum::extract::FromRequestParts<()>>::from_request_parts(
                &mut parts,
                &(),
            )
            .await
        {
            return ws
                .on_upgrade(move |socket| handle_raw_ws(socket, state))
                .into_response();
        }
    }
    crate::express_helpers::json_response(
        axum::http::StatusCode::OK,
        &serde_json::json!({ "ok": true, "service": "puls-backend" }),
    )
}

async fn raw_ws_handler(
    ws: WebSocketUpgrade,
    Extension(state): Extension<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_raw_ws(socket, state))
}

async fn handle_raw_ws(mut socket: WebSocket, state: Arc<AppState>) {
    let mut rx = state.event_tx.subscribe();
    let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
    ping_interval.tick().await;

    loop {
        tokio::select! {
            _ = ping_interval.tick() => {
                if socket.send(Message::Text(r#"{"type":"ping","ts":0}"#.into())).await.is_err() {
                    break;
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(bus_evt) if bus_evt.event == events::TRADE_COMPLETE => {
                        let safe = sanitize_payload(events::TRADE_COMPLETE, &bus_evt.payload);
                        let txt = serde_json::to_string(&safe).unwrap_or_default();
                        if socket.send(Message::Text(txt.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn trade_stream_sse(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<SseQuery>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let market_filter = q
        .market_id
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());
    let rx = state.event_tx.subscribe();
    let live_stream = BroadcastStream::new(rx).filter_map(move |res| {
        let Ok(evt) = res else {
            return None;
        };
        if evt.event != events::TRADE_COMPLETE && evt.event != events::TRADE_CREATED {
            return None;
        }
        if let Some(ref mf) = market_filter {
            let mid = evt
                .payload
                .get("market_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if &mid != mf {
                return None;
            }
        }
        let safe = sanitize_payload(evt.event, &evt.payload);
        let data = serde_json::to_string(&safe).unwrap_or_default();
        Some(Ok(Event::default().event("trade").data(data)))
    });
    let initial = tokio_stream::once(Ok::<Event, Infallible>(
        Event::default().comment("connected"),
    ));
    let stream = initial.chain(live_stream);

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("heartbeat"),
    )
}
