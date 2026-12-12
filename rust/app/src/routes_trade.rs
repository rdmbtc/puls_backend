use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::SecondsFormat;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::arc;
use crate::auth;
use crate::circle;
use crate::express_helpers::{check_route_limiter, json_response, json_response_wire, v8_num};
use crate::state::{AppState, epoch_ms, events};
use crate::x402::resolve_agent_display_name;

const ALLOWED_RPC_METHODS: &[&str] = &[
    "eth_call",
    "eth_blockNumber",
    "eth_getBalance",
    "eth_getLogs",
    "eth_estimateGas",
    "eth_gasPrice",
    "eth_getTransactionByHash",
    "eth_getTransactionReceipt",
    "eth_getTransactionCount",
    "eth_chainId",
    "net_version",
];

#[derive(Deserialize, Default)]
pub struct UserIdQuery {
    #[serde(rename = "userId")]
    pub user_id: Option<String>,
    pub auth_token: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct MarketsQuery {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Deserialize, Default)]
pub struct SlugQuery {
    pub slug: Option<String>,
    pub hours: Option<i64>,
    #[serde(rename = "clobTokenId")]
    pub clob_token_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct RecentTradesQuery {
    pub limit: Option<i64>,
    #[serde(rename = "marketId")]
    pub market_id: Option<String>,
    pub question: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct TxStatusQuery {
    #[serde(rename = "txId")]
    pub tx_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct LeaderboardQuery {
    pub sort: Option<String>,
    pub limit: Option<i64>,
    #[serde(rename = "type", alias = "kind")]
    pub kind: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct EconomyQuery {
    pub limit: Option<usize>,
}

#[derive(Deserialize, Default)]
pub struct ImageProxyQuery {
    pub url: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct QuickNodeQuery {
    pub secret: Option<String>,
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/api/rpc-proxy", post(rpc_proxy))
        .route(
            "/api/wallet/connect-external",
            post(wallet_connect_external),
        )
        .route("/api/wallet/get-or-create", post(wallet_get_or_create))
        .route("/api/wallet/balance", get(wallet_balance))
        .route("/api/wallet/withdraw", post(wallet_withdraw))
        .route("/api/wallet/export", get(wallet_export))
        .route("/api/markets", get(markets_list))
        .route("/api/market/activate", post(market_activate))
        .route("/api/markets/create", post(markets_create))
        .route(
            "/api/markets/create-from-news",
            post(markets_create_from_news),
        )
        .route("/api/market/info", get(market_info))
        .route(
            "/api/market/resolution-status",
            get(market_resolution_status),
        )
        .route("/api/market/price-history", get(market_price_history))
        .route("/api/market/resolve", post(market_resolve))
        .route("/api/trade/buy", post(trade_buy))
        .route("/api/trade/sell", post(trade_sell))
        .route("/api/trade/claim", post(trade_claim))
        .route("/api/trade/claim-all", post(trade_claim_all))
        .route("/api/trade/status", get(trade_status))
        .route("/api/trade/save-external", post(trade_save_external))
        .route("/api/trade/claim-external", post(trade_claim_external))
        .route("/api/trade/recent", get(trade_recent))
        .route("/api/trade/limit-order", post(limit_order_place))
        .route("/api/trade/limit-orders", get(limit_orders_list))
        .route("/api/trade/limit-order/cancel", post(limit_order_cancel))
        .route("/api/portfolio", get(portfolio_get))
        .route("/api/stats", get(stats_get))
        .route("/api/live", get(live_get))
        .route("/api/economy/feed", get(economy_feed))
        .route("/api/leaderboard", get(leaderboard_get))
        .route("/api/profile/{userId}", get(profile_get))
        .route("/api/profile/update", post(profile_update))
        .route("/api/webhook/circle", post(webhook_circle))
        .route("/api/webhook/quicknode", post(webhook_quicknode))
        .route("/api/image-proxy", get(image_proxy))
        .route("/api/og/market/{slug}", get(og_market_svg))
}

fn clamp_price(v: Option<&Value>) -> f64 {
    let f = v
        .and_then(|val| {
            val.as_f64()
                .or_else(|| val.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0.5);
    if f.is_finite() {
        f.clamp(0.01, 0.99)
    } else {
        0.5
    }
}

fn json_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn json_f64(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|val| {
        val.as_f64()
            .or_else(|| val.as_str().and_then(|s| s.trim().parse().ok()))
    })
}

async fn rpc_proxy(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let rpc_decision =
        match crate::express_helpers::take_route_limiter(&state.limiters.rpc, &headers) {
            Ok(d) => d,
            Err(resp) => return resp,
        };
    let mut resp = rpc_proxy_inner(state, body).await;
    crate::express_helpers::attach_route_limiter_headers(&mut resp, &rpc_decision);
    resp
}

fn rpc_immutable_cache() -> &'static crate::cache::TtlCache {
    static C: std::sync::OnceLock<crate::cache::TtlCache> = std::sync::OnceLock::new();
    C.get_or_init(|| crate::cache::TtlCache::new(Duration::from_secs(3600), 500))
}

fn rpc_stale_cache() -> &'static crate::cache::TtlCache {
    static C: std::sync::OnceLock<crate::cache::TtlCache> = std::sync::OnceLock::new();
    C.get_or_init(|| crate::cache::TtlCache::new(Duration::from_secs(300), 1000))
}

async fn rpc_proxy_inner(state: Arc<AppState>, body: Value) -> Response {
    let Some(method) = body.get("method").and_then(Value::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "method required" }),
        );
    };
    if !ALLOWED_RPC_METHODS.contains(&method) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": format!("Forbidden RPC method: {method}") }),
        );
    }

    let params = body.get("params").cloned().unwrap_or_else(|| json!([]));
    let id_val = body.get("id").cloned().unwrap_or_else(|| json!(1));
    let jsonrpc = body.get("jsonrpc").and_then(Value::as_str).unwrap_or("2.0");

    let is_immutable = matches!(
        method,
        "eth_chainId" | "net_version" | "eth_getTransactionReceipt"
    );
    let cacheable = is_immutable
        || matches!(
            method,
            "eth_call"
                | "eth_blockNumber"
                | "eth_gasPrice"
                | "eth_getBalance"
                | "eth_getTransactionCount"
        );
    let cache_key = if cacheable {
        Some(format!("{method}:{params}"))
    } else {
        None
    };

    if let Some(ref ck) = cache_key {
        if is_immutable && let Some(hit) = rpc_immutable_cache().get(ck).await {
            return json_response(StatusCode::OK, &hit);
        }
        if let Some(hit) = state.rpc_cache.get(ck).await {
            return json_response(StatusCode::OK, &hit);
        }
    }

    let req_payload = json!({
        "jsonrpc": jsonrpc,
        "id": id_val,
        "method": method,
        "params": params,
    });

    for url in arc::rpc_urls() {
        let Ok(resp) = state
            .http
            .post(&url)
            .timeout(Duration::from_secs(8))
            .json(&req_payload)
            .send()
            .await
        else {
            continue;
        };
        if resp.status().as_u16() == 429 || resp.status().as_u16() >= 500 {
            continue;
        }
        if let Ok(text) = resp.text().await
            && let Ok(parsed) = serde_json::from_str::<Value>(&text)
        {
            if let Some(ck) = cache_key
                && parsed.get("error").is_none()
                && (method != "eth_getTransactionReceipt"
                    || parsed.get("result").is_some_and(|r| !r.is_null()))
            {
                if is_immutable {
                    rpc_immutable_cache().set(ck.clone(), parsed.clone()).await;
                }
                state.rpc_cache.set(ck.clone(), parsed.clone()).await;
                rpc_stale_cache().set(ck, parsed.clone()).await;
            }
            return json_response(StatusCode::OK, &parsed);
        }
    }

    if let Some(ref ck) = cache_key
        && let Some(stale) = rpc_stale_cache().get(ck).await
    {
        return json_response(StatusCode::OK, &stale);
    }

    json_response(
        StatusCode::BAD_GATEWAY,
        &json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": { "code": -32603, "message": "Upstream RPC nodes unavailable" }
        }),
    )
}

async fn wallet_connect_external(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let strict_decision =
        match crate::express_helpers::take_route_limiter(&state.limiters.strict, &headers) {
            Ok(d) => d,
            Err(resp) => return resp,
        };
    let Some(addr) = json_str(&body, "address") else {
        let mut resp = json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Valid Ethereum address required" }),
        );
        crate::express_helpers::attach_route_limiter_headers(&mut resp, &strict_decision);
        return resp;
    };
    let norm_addr = addr.to_lowercase();
    let norm_uid = json_str(&body, "userId").unwrap_or_else(|| format!("eth_{norm_addr}"));
    let wid = format!("ext_{norm_addr}");
    circle::save_wallet(&state, &norm_uid, &wid, Some(&norm_addr)).await;
    let mut resp = json_response(
        StatusCode::OK,
        &json!({ "ok": true, "userId": norm_uid, "address": norm_addr, "walletId": wid }),
    );
    crate::express_helpers::attach_route_limiter_headers(&mut resp, &strict_decision);
    resp
}

async fn wallet_get_or_create(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let body_tok = json_str(&body, "auth_token");
    let user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => {
            if body_tok.is_some() {
                match auth::authenticate_user(
                    &state,
                    &headers,
                    None,
                    body_uid.as_deref(),
                    None,
                    body_tok.as_deref(),
                )
                .await
                {
                    Ok(u2) => u2,
                    Err((st2, err2)) => return json_response(st2, &err2),
                }
            } else {
                return json_response(st, &err);
            }
        }
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/wallet/get-or-create") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let uid = user.user_id;
    if let Some(existing) = circle::get_wallet_id(&state, &uid).await {
        let info = circle::get_wallet_info(&state, &existing).await;
        return json_response(StatusCode::OK, &info.to_json());
    }

    {
        let mut creating = state.wallet_creating.lock().await;
        if creating.contains(&uid) {
            drop(creating);
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Some(wid) = circle::get_wallet_id(&state, &uid).await {
                    let info = circle::get_wallet_info(&state, &wid).await;
                    return json_response(StatusCode::OK, &info.to_json());
                }
            }
        } else {
            creating.insert(uid.clone());
        }
    }

    let res = async {
        let set_id = circle::ensure_wallet_set(&state).await?;
        let (wid, addr) = circle::create_arc_wallet(&state, &set_id).await?;
        circle::save_wallet(&state, &uid, &wid, Some(&addr)).await;
        let info = circle::get_wallet_info(&state, &wid).await;
        Ok::<Value, String>(info.to_json())
    }
    .await;

    {
        let mut creating = state.wallet_creating.lock().await;
        creating.remove(&uid);
    }

    match res {
        Ok(v) => json_response(StatusCode::OK, &v),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn wallet_balance(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, q.user_id.as_deref(), None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let uid = user.user_id;
    let ext_addr = if uid.starts_with("0x") {
        Some(uid.as_str())
    } else {
        uid.strip_prefix("eth_0x")
            .map(|_rest| &uid[4..])
            .filter(|s| s.starts_with("0x"))
    };

    if let Some(addr) = ext_addr {
        let ck = format!("v1:usdc-balance:{}", addr.to_lowercase());
        if let Some(cached) = state.valkey.get_json(&ck).await
            && cached.get("usdcBalance").and_then(Value::as_str).is_some()
        {
            return json_response(StatusCode::OK, &cached);
        }
        let (balance, ok_bal) = match arc::get_usdc_balance_micro(&state, addr).await {
            Ok(micro) => (format!("{:.2}", (micro as f64) / 1_000_000.0), true),
            Err(_) => ("0.00".to_string(), false),
        };
        let out = json!({ "usdcBalance": balance });
        if ok_bal {
            state.valkey.set_json(&ck, &out, 15).await;
        }
        return json_response(StatusCode::OK, &out);
    }

    let Some(wid) = circle::get_wallet_id(&state, &uid).await else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Wallet not found" }),
        );
    };
    let info = circle::get_wallet_info(&state, &wid).await;
    json_response(StatusCode::OK, &json!({ "usdcBalance": info.usdc_balance }))
}

async fn wallet_withdraw(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let body_tok = json_str(&body, "auth_token");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        body_tok.as_deref(),
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/wallet/withdraw") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let to = json_str(&body, "to").unwrap_or_default();
    if to.len() != 42 || !to.starts_with("0x") || !to[2..].bytes().all(|b| b.is_ascii_hexdigit()) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Enter a valid Arc (0x) address." }),
        );
    }
    let amount = json_f64(&body, "amountUsdc").unwrap_or(0.0);
    if !amount.is_finite() || amount <= 0.0 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Enter a valid amount." }),
        );
    }

    let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Wallet not found" }),
        );
    };
    let info = circle::get_wallet_info(&state, &wid).await;
    if to.eq_ignore_ascii_case(&info.address) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "That's your own wallet address." }),
        );
    }
    let have = info.usdc_balance.parse::<f64>().unwrap_or(0.0);
    if have < amount {
        return json_response(
            StatusCode::PAYMENT_REQUIRED,
            &json!({ "error": format!("Insufficient balance (have {} USDC).", info.usdc_balance) }),
        );
    }

    let micro = ((amount * 1_000_000.0).round() as u128).to_string();
    let tx_id = match circle::create_contract_execution_tx(
        &state,
        &wid,
        arc::USDC_ADDRESS,
        "transfer(address,uint256)",
        vec![json!(to), json!(micro)],
    )
    .await
    {
        Ok((id, _)) => id,
        Err(_) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &json!({ "error": "Withdrawal failed, please try again." }),
            );
        }
    };

    let mut tx_hash = None;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        if let Ok(tx) = circle::get_transaction(&state, &tx_id).await {
            if let Some(h) = tx
                .pointer("/data/transaction/txHash")
                .and_then(Value::as_str)
            {
                tx_hash = Some(h.to_string());
                break;
            }
            if matches!(
                tx.pointer("/data/transaction/state")
                    .and_then(Value::as_str),
                Some("FAILED" | "DENIED" | "CANCELLED")
            ) {
                break;
            }
        }
    }

    let explorer = tx_hash
        .as_ref()
        .map(|h| format!("https://testnet.arcscan.app/tx/{h}"));
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "amountUsdc": amount,
            "to": to,
            "txId": tx_id,
            "txHash": tx_hash,
            "explorerUrl": explorer,
        }),
    )
}

async fn wallet_export(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        q.user_id.as_deref(),
        None,
        q.auth_token.as_deref(),
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/wallet/export") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Wallet not found" }),
        );
    };
    let info = circle::get_wallet_info(&state, &wid).await;
    let rpc = arc::rpc_urls()
        .into_iter()
        .next()
        .unwrap_or_else(|| arc::PUBLIC_ARC_RPC.to_string());
    json_response(
        StatusCode::OK,
        &json!({
            "walletId": info.wallet_id,
            "address": info.address,
            "usdcBalance": info.usdc_balance,
            "exactUsdcBalance": info.exact_usdc_balance,
            "network": "Arc Testnet",
            "chainId": arc::ARC_CHAIN_ID,
            "rpc": rpc,
            "explorer": format!("https://testnet.arcscan.app/address/{}", info.address),
            "note": "Circle MPC wallet. Private key managed by Circle.",
        }),
    )
}

pub(crate) async fn get_market_activity_agg(
    state: &AppState,
) -> (HashMap<String, (usize, usize, f64)>, HashMap<String, usize>) {
    if let Some(hit) = state.activity_agg_cache.get("agg").await {
        let mut tmap = HashMap::new();
        let mut cmap = HashMap::new();
        if let Some(obj) = hit.get("trades").and_then(Value::as_object) {
            for (k, v) in obj {
                let trades = v.get("t").and_then(Value::as_u64).unwrap_or(0) as usize;
                let holders = v.get("h").and_then(Value::as_u64).unwrap_or(0) as usize;
                let vol = v.get("v").and_then(Value::as_f64).unwrap_or(0.0);
                tmap.insert(k.clone(), (trades, holders, vol));
            }
        }
        if let Some(obj) = hit.get("comments").and_then(Value::as_object) {
            for (k, v) in obj {
                cmap.insert(k.clone(), v.as_u64().unwrap_or(0) as usize);
            }
        }
        return (tmap, cmap);
    }

    let mut tmap: HashMap<String, (usize, HashSet<String>, f64)> = HashMap::new();
    let mut cmap: HashMap<String, usize> = HashMap::new();

    for t in state.puls_cache.recent_trades(2000) {
        if let Some(mid) = t.get("market_id").and_then(Value::as_str) {
            let entry = tmap
                .entry(mid.to_lowercase())
                .or_insert_with(|| (0, HashSet::new(), 0.0));
            entry.0 += 1;
            if let Some(uid) = t.get("user_id").and_then(Value::as_str) {
                entry.1.insert(uid.to_string());
            }
            entry.2 += json_f64(&t, "usdc_amount").unwrap_or(0.0);
        }
    }

    if let Some(hit) = state.market_comments_cache.get("market_counts").await
        && let Some(obj) = hit.as_object()
    {
        for (tid, cnt) in obj {
            cmap.insert(tid.clone(), cnt.as_u64().unwrap_or(0) as usize);
        }
    } else if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = async {
            let mut tx = crate::db::begin_aggregate_read(pool).await?;
            let rows = sqlx::query_as::<_, (String, i64)>(
                "SELECT target_id, COUNT(*) FROM comments WHERE target_type = 'market' GROUP BY target_id",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok::<_, sqlx::Error>(rows)
        }.await
    {
        for (tid, cnt) in rows {
            cmap.insert(tid, cnt as usize);
        }
        let ser: serde_json::Map<String, Value> = cmap
            .iter()
            .map(|(k, c)| (k.clone(), Value::from(*c)))
            .collect();
        state
            .market_comments_cache
            .set("market_counts".to_string(), Value::Object(ser))
            .await;
    }

    let final_t: HashMap<String, (usize, usize, f64)> = tmap
        .into_iter()
        .map(|(k, (t, h, v))| (k, (t, h.len(), v)))
        .collect();

    let ser_t: serde_json::Map<String, Value> = final_t
        .iter()
        .map(|(k, (t, h, v))| (k.clone(), json!({ "t": t, "h": h, "v": v })))
        .collect();
    let ser_c: serde_json::Map<String, Value> = cmap
        .iter()
        .map(|(k, c)| (k.clone(), Value::from(*c)))
        .collect();
    state
        .activity_agg_cache
        .set(
            "agg".to_string(),
            json!({ "trades": ser_t, "comments": ser_c }),
        )
        .await;

    (final_t, cmap)
}

const MASTER_MARKETS_KEY: &str = "v1:markets:master:150";
const MASTER_MARKETS_LIMIT: usize = 150;

/// Project a raw Gamma/merged market object down to the fields actually consumed by
/// Flutter, web dashboards, and API clients (~85% payload reduction vs raw 92-key Gamma JSON).
pub(crate) fn slim_market_json(val: Value) -> Value {
    let Value::Object(mut obj) = val else {
        return val;
    };
    const KEEP_KEYS: &[&str] = &[
        "id",
        "slug",
        "contractAddress",
        "question",
        "category",
        "outcomePrices",
        "outcomes",
        "yesPrice",
        "noPrice",
        "poolYes",
        "poolNo",
        "totalVolume",
        "volumeNum",
        "volume",
        "liquidityNum",
        "liquidity",
        "volume24hr",
        "oneDayPriceChange",
        "lastTradePrice",
        "bestBid",
        "bestAsk",
        "spread",
        "competitive",
        "clobTokenIds",
        "endDate",
        "endDateIso",
        "image",
        "featured",
        "new",
        "active",
        "closed",
        "ended",
        "resolved",
        "outcome",
        "acceptingOrders",
        "createdByAgent",
        "creatorId",
        "pulsTrades",
        "pulsHolders",
        "pulsVolume",
        "commentsCount",
    ];
    let mut out = serde_json::Map::with_capacity(KEEP_KEYS.len() + 2);
    for &k in KEEP_KEYS {
        if let Some(v) = obj.remove(k) {
            out.insert(k.to_string(), v);
        }
    }
    if let Some(Value::String(desc)) = obj.remove("description") {
        let trimmed = if desc.chars().count() > 500 {
            let mut s: String = desc.chars().take(497).collect();
            s.push_str("...");
            s
        } else {
            desc
        };
        out.insert("description".to_string(), Value::String(trimmed));
    }
    // Preserve minimal event category hints (title, tags[].label, series[].slug) without 2KB Gamma bloat.
    if let Some(Value::Array(events)) = obj.remove("events")
        && let Some(Value::Object(ev)) = events.into_iter().next()
    {
        let mut min_ev = serde_json::Map::new();
        if let Some(title) = ev.get("title").cloned() {
            min_ev.insert("title".to_string(), title);
        }
        if let Some(Value::Array(tags)) = ev.get("tags") {
            let min_tags: Vec<Value> = tags
                .iter()
                .take(3)
                .filter_map(|t| t.get("label").and_then(Value::as_str))
                .map(|lbl| json!({ "label": lbl }))
                .collect();
            if !min_tags.is_empty() {
                min_ev.insert("tags".to_string(), Value::Array(min_tags));
            }
        }
        if let Some(series) = ev.get("series") {
            let slug_val = match series {
                Value::Array(arr) => arr
                    .first()
                    .and_then(|s| s.get("slug"))
                    .and_then(Value::as_str),
                Value::Object(m) => m.get("slug").and_then(Value::as_str),
                _ => None,
            };
            if let Some(sl) = slug_val {
                min_ev.insert("series".to_string(), json!([{ "slug": sl }]));
            }
        }
        if !min_ev.is_empty() {
            out.insert("events".to_string(), Value::Array(vec![Value::Object(min_ev)]));
        }
    }
    Value::Object(out)
}

async fn markets_list(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<MarketsQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0);
    let ck = format!("v1:markets:slice:{limit}:{offset}");
    let st = Arc::clone(&state);

    // Most traffic (limit=100&offset=0, 50&0, 50&50, 15&0, 10&0) slices from one shared master snapshot.
    if offset + limit <= MASTER_MARKETS_LIMIT {
        let wire = state
            .valkey
            .get_or_swr_wire_if(
                &ck,
                20,
                300,
                |v| v.as_array().is_some_and(|a| !a.is_empty()),
                move || async move {
                    let st_m = Arc::clone(&st);
                    let master = st
                        .valkey
                        .get_or_swr_if(
                            MASTER_MARKETS_KEY,
                            25,
                            600,
                            |v| v.as_array().is_some_and(|a| !a.is_empty()),
                            move || async move {
                                compute_markets_list(&st_m, MASTER_MARKETS_LIMIT, 0).await
                            },
                        )
                        .await;
                    if let Value::Array(items) = master {
                        let sliced: Vec<Value> = items
                            .into_iter()
                            .skip(offset)
                            .take(limit)
                            .collect();
                        Value::Array(sliced)
                    } else {
                        Value::Array(Vec::new())
                    }
                },
            )
            .await;
        return json_response_wire(StatusCode::OK, &wire);
    }

    let wire = state
        .valkey
        .get_or_swr_wire_if(
            &ck,
            25,
            300,
            |v| v.as_array().is_some_and(|a| !a.is_empty()),
            move || async move { compute_markets_list(&st, limit, offset).await },
        )
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_markets_list(state: &Arc<AppState>, limit: usize, offset: usize) -> Value {
    let gamma_path = format!(
        "/markets?limit={limit}&active=true&closed=false&order=volume&ascending=false&offset={offset}"
    );
    let ((trade_agg, comment_agg), gamma_res) = tokio::join!(
        get_market_activity_agg(state),
        arc::fetch_gamma(state, &gamma_path)
    );
    let now_ms = epoch_ms();
    let now_sec = (now_ms / 1000).max(0);

    let mut user_rows: Vec<(Value, String, i64, String)> = Vec::new();
    let mut unique_cas: HashSet<String> = HashSet::new();

    for row in state.puls_cache.all_markets() {
        if row.get("is_user_created").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if row.get("archived").and_then(Value::as_bool) == Some(true)
            || row.get("resolved").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let deadline_sec = row.get("deadline").and_then(Value::as_i64).unwrap_or(0);
        if deadline_sec > 0 && deadline_sec * 1000 <= now_ms {
            continue;
        }
        let slug = row.get("slug").and_then(Value::as_str).unwrap_or("").to_string();
        if arc::slug_event_date_passed(&slug, now_sec) {
            continue;
        }
        let ca = row
            .get("contract_address")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !ca.is_empty() {
            unique_cas.insert(ca.to_lowercase());
        }
        user_rows.push((row, slug, deadline_sec, ca));
    }

    let mut gamma_rows: Vec<(Value, Option<Value>)> = Vec::new();
    if let Ok(Value::Array(pm_list)) = gamma_res {
        for j in pm_list {
            let slug = j
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cached = state.puls_cache.market_by_slug(&slug);
            let cached_archived = cached
                .as_ref()
                .and_then(|c| c.get("archived").and_then(Value::as_bool))
                == Some(true);
            if cached_archived || arc::is_stale_gamma_market(&j, &slug, now_sec) {
                continue;
            }
            if let Some(ref c) = cached
                && let Some(ca) = c.get("contract_address").and_then(Value::as_str).map(str::trim)
                && !ca.is_empty()
            {
                unique_cas.insert(ca.to_lowercase());
            }
            gamma_rows.push((j, cached));
        }
    }

    let mut info_map: HashMap<String, arc::MarketOnChainInfo> = HashMap::new();
    if !unique_cas.is_empty() {
        let sem = Arc::new(tokio::sync::Semaphore::new(16));
        let mut join_set = tokio::task::JoinSet::new();
        for ca in unique_cas {
            let st = Arc::clone(state);
            let sem = Arc::clone(&sem);
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let res = arc::get_market_info_cached(&st, &ca).await;
                (ca, res)
            });
        }
        let _ = tokio::time::timeout(Duration::from_millis(2500), async {
            while let Some(joined) = join_set.join_next().await {
                if let Ok((ca, Ok(info))) = joined {
                    info_map.insert(ca.to_lowercase(), info);
                }
            }
        })
        .await;
    }

    let mut merged: Vec<Value> = Vec::new();

    for (row, slug, deadline_sec, ca) in user_rows {
        let mut yes_price = 0.5_f64;
        let mut no_price = 0.5_f64;
        let mut pool_yes = 0.0_f64;
        let mut pool_no = 0.0_f64;
        let mut total_vol = 0.0_f64;
        let mut resolved_on_chain = false;

        if !ca.is_empty()
            && let Some(info) = info_map.get(&ca.to_lowercase())
        {
            resolved_on_chain = info.resolved;
            pool_yes = (info.yes_outstanding as f64) / 1_000_000.0;
            pool_no = (info.no_outstanding as f64) / 1_000_000.0;
            let b_val = 10.0;
            let max_q = pool_yes.max(pool_no);
            let exp_y = ((pool_yes - max_q) / b_val).exp();
            let exp_n = ((pool_no - max_q) / b_val).exp();
            yes_price = exp_y / (exp_y + exp_n);
            no_price = exp_n / (exp_y + exp_n);
            total_vol = pool_yes + pool_no;
        }
        if resolved_on_chain {
            continue;
        }
        let end_iso = chrono::DateTime::from_timestamp(deadline_sec, 0)
            .unwrap_or_default()
            .to_rfc3339_opts(SecondsFormat::Millis, true);

        merged.push(json!({
            "id": slug,
            "slug": slug,
            "contractAddress": ca,
            "question": row.get("title").and_then(Value::as_str).unwrap_or(&slug),
            "description": row.get("description").and_then(Value::as_str).unwrap_or(""),
            "category": row.get("category").and_then(Value::as_str).unwrap_or("General"),
            "yesPrice": (yes_price * 10000.0).round() / 10000.0,
            "noPrice": (no_price * 10000.0).round() / 10000.0,
            "poolYes": pool_yes,
            "poolNo": pool_no,
            "resolved": row.get("resolved").and_then(Value::as_bool).unwrap_or(false),
            "outcome": row.get("outcome").cloned().unwrap_or(Value::Null),
            "totalVolume": total_vol,
            "image": row.get("image_url").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or(""),
            "endDateIso": end_iso,
            "endDate": end_iso,
            "outcomePrices": format!("[\"{yes_price}\",\"{no_price}\"]"),
            "featured": false,
            "ended": false,
            "acceptingOrders": true,
            "createdByAgent": row.get("created_by_agent").and_then(Value::as_bool).unwrap_or(false),
            "creatorId": row.get("creator_id").cloned().unwrap_or(Value::Null),
        }));
    }

    for (mut j, cached) in gamma_rows {
            let Some(obj) = j.as_object_mut() else {
                continue;
            };
            let mut contract_addr: Value = Value::Null;
            let mut resolved = false;
            let mut outcome: Value = Value::Null;
            let mut oc_yes = None;
            let mut pool_yes: Value = Value::Null;
            let mut pool_no: Value = Value::Null;
            let mut total_vol: Value = Value::Null;

            if let Some(ref c) = cached {
                contract_addr = c.get("contract_address").cloned().unwrap_or(Value::Null);
                resolved = c.get("resolved").and_then(Value::as_bool).unwrap_or(false);
                outcome = c.get("outcome").cloned().unwrap_or(Value::Null);
                if let Some(ca) = contract_addr.as_str()
                    && let Some(info) = info_map.get(&ca.trim().to_lowercase())
                {
                    let py = (info.yes_outstanding as f64) / 1_000_000.0;
                    let pn = (info.no_outstanding as f64) / 1_000_000.0;
                    let max_q = py.max(pn);
                    let ey = ((py - max_q) / 10.0).exp();
                    let en = ((pn - max_q) / 10.0).exp();
                    oc_yes = Some(ey / (ey + en));
                    pool_yes = json!(py);
                    pool_no = json!(pn);
                    total_vol = json!(py + pn);
                    resolved = info.resolved;
                    outcome = json!(info.outcome);
                }
            }
            if resolved {
                continue;
            }

            let pm_yes = obj
                .get("outcomePrices")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
                .and_then(|v| {
                    v.first().and_then(|x| {
                        x.as_str()
                            .and_then(|s| s.parse::<f64>().ok())
                            .or_else(|| x.as_f64())
                    })
                });
            let (shown_yes, shown_no) = arc::display_prices(oc_yes, pm_yes);

            let accepting = obj.get("acceptingOrders").and_then(Value::as_bool) != Some(false);
            let mut img_url = obj
                .get("image")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    obj.get("icon")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| {
                    obj.get("events")
                        .and_then(|v| v.pointer("/0/image"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| {
                    obj.get("events")
                        .and_then(|v| v.pointer("/0/icon"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if img_url.is_empty()
                && let Some(ref c) = cached
                && let Some(ci) = c
                    .get("image_url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            {
                img_url = ci.trim().to_string();
            }
            if !img_url.is_empty() {
                obj.insert("image".to_string(), Value::String(img_url));
            }
            obj.insert("contractAddress".to_string(), contract_addr);
            obj.insert(
                "yesPrice".to_string(),
                json!((shown_yes * 10000.0).round() / 10000.0),
            );
            obj.insert(
                "noPrice".to_string(),
                json!((shown_no * 10000.0).round() / 10000.0),
            );
            obj.insert("poolYes".to_string(), pool_yes);
            obj.insert("poolNo".to_string(), pool_no);
            obj.insert("resolved".to_string(), Value::Bool(resolved));
            obj.insert("outcome".to_string(), outcome);
            obj.insert("totalVolume".to_string(), total_vol);
            obj.insert("ended".to_string(), Value::Bool(false));
            obj.insert("acceptingOrders".to_string(), Value::Bool(accepting));
            merged.push(j);
    }

    for item in &mut merged {
        if let Some(obj) = item.as_object_mut() {
            let ca = obj
                .get("contractAddress")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            let slug = obj.get("slug").and_then(Value::as_str).unwrap_or("");
            let (trades, holders, vol) = trade_agg.get(&ca).copied().unwrap_or((0, 0, 0.0));
            let comments = comment_agg
                .get(id)
                .or_else(|| comment_agg.get(slug))
                .copied()
                .unwrap_or(0);
            obj.insert("pulsTrades".to_string(), json!(trades));
            obj.insert("pulsHolders".to_string(), json!(holders));
            obj.insert(
                "pulsVolume".to_string(),
                json!((vol * 100.0).round() / 100.0),
            );
            obj.insert("commentsCount".to_string(), json!(comments));
        }
    }

    merged.sort_by(|a, b| {
        let ha = a.get("pulsHolders").and_then(Value::as_u64).unwrap_or(0);
        let hb = b.get("pulsHolders").and_then(Value::as_u64).unwrap_or(0);
        hb.cmp(&ha).then_with(|| {
            let ta = a.get("pulsTrades").and_then(Value::as_u64).unwrap_or(0);
            let tb = b.get("pulsTrades").and_then(Value::as_u64).unwrap_or(0);
            tb.cmp(&ta)
        })
    });

    // Backfill missing market images with real entity thumbnails (cached in Valkey).
    let mut gamma_img_map: HashMap<String, String> = HashMap::new();
    for item in &merged {
        if let Some(s) = item.get("slug").and_then(Value::as_str)
            && let Some(im) = item
                .get("image")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        {
            gamma_img_map.insert(s.to_string(), im.to_string());
        }
    }
    let mut missing_topics: Vec<(String, String)> = Vec::new();
    for item in &mut merged {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let cur = obj
            .get("image")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if !cur.is_empty() {
            continue;
        }
        let slug = obj.get("slug").and_then(Value::as_str).unwrap_or("");
        if let Some(found) = gamma_img_map.get(slug) {
            obj.insert("image".to_string(), Value::String(found.clone()));
            continue;
        }
        let q_txt = obj.get("question").and_then(Value::as_str).unwrap_or("");
        let cat_txt = obj.get("category").and_then(Value::as_str).unwrap_or("");
        let topic = extract_image_topic(q_txt, cat_txt);
        if !topic.is_empty() {
            let cache_key = format!(
                "v1:img:topic:{}",
                topic.to_ascii_lowercase().replace(' ', "_")
            );
            if let Some(hit) = state.valkey.get_l1_fresh(&cache_key) {
                if let Some(img) = hit.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    obj.insert("image".to_string(), Value::String(img.to_string()));
                }
            } else if missing_topics.len() < 10 {
                missing_topics.push((q_txt.to_string(), cat_txt.to_string()));
            }
        }
    }
    // Warm uncached topic thumbnails asynchronously so /api/markets never blocks on Wikipedia.
    if !missing_topics.is_empty() {
        let st_bg = Arc::clone(state);
        tokio::spawn(async move {
            let mut set = tokio::task::JoinSet::new();
            for (q_txt, cat_txt) in missing_topics {
                let st_i = Arc::clone(&st_bg);
                set.spawn(async move {
                    let _ = resolve_topic_thumbnail(&st_i, &q_txt, &cat_txt).await;
                });
            }
            while set.join_next().await.is_some() {}
        });
    }

    Value::Array(merged.into_iter().map(slim_market_json).collect())
}

fn extract_image_topic(question: &str, category: &str) -> String {
    if let Some(start) = question.find('(')
        && let Some(end) = question[start + 1..].find(')')
    {
        let inner = question[start + 1..start + 1 + end].trim();
        if inner.len() >= 3 && inner.len() <= 48 && inner != "SPY" {
            return inner.to_string();
        }
    }
    let cleaned = question
        .trim_start_matches("Will ")
        .trim_start_matches("will ")
        .trim_start_matches("the ")
        .trim_start_matches("The ");
    for sep in [
        " win ",
        " finish ",
        " have ",
        " close ",
        " play ",
        " reach ",
        " be ",
        " hit ",
        " surpass ",
        " exceed ",
        " score ",
        " vs ",
        " vs. ",
        " at ",
        " in ",
        " on ",
    ] {
        if let Some(idx) = cleaned.find(sep) {
            let candidate = cleaned[..idx].trim().trim_matches(':').trim();
            if candidate.len() >= 3 && candidate.len() <= 52 {
                return candidate.to_string();
            }
        }
    }
    let low = question.to_ascii_lowercase();
    if low.contains("bitcoin") || low.contains("btc") {
        return "Bitcoin".to_string();
    }
    if low.contains("ethereum") || low.contains("eth") {
        return "Ethereum".to_string();
    }
    if low.contains("solana") || low.contains("sol") {
        return "Solana".to_string();
    }
    if low.contains("fed ") || low.contains("federal reserve") || low.contains("fomc") {
        return "Federal Reserve".to_string();
    }
    if low.contains("s&p 500") || low.contains("spy") {
        return "S&P 500".to_string();
    }
    match category.trim() {
        "Crypto" => "Bitcoin".to_string(),
        "Politics" => "United States Capitol".to_string(),
        "Sports" => "Association football".to_string(),
        "Macro" | "Finance" => "Wall Street".to_string(),
        _ => "Prediction market".to_string(),
    }
}

async fn resolve_topic_thumbnail(
    state: &AppState,
    question: &str,
    category: &str,
) -> Option<String> {
    let topic = extract_image_topic(question, category);
    if topic.is_empty() {
        return None;
    }
    let cache_key = format!(
        "v1:img:topic:{}",
        topic.to_ascii_lowercase().replace(' ', "_")
    );
    if let Some(hit) = state.valkey.get_json(&cache_key).await {
        return hit
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }

    let wiki_title = topic.replace(' ', "_");
    let url = format!(
        "https://en.wikipedia.org/api/rest_v1/page/summary/{}",
        url_encode_component(&wiki_title)
    );
    let mut found: Option<String> = None;
    if let Ok(resp) = state
        .http
        .get(&url)
        .header(
            crate::reqwest::header::USER_AGENT,
            "PulsMarketImageBot/1.0 (https://pulsmarket.tech)",
        )
        .timeout(Duration::from_millis(1800))
        .send()
        .await
        && resp.status().is_success()
        && let Ok(val) = resp.json::<Value>().await
    {
        found = val
            .pointer("/thumbnail/source")
            .or_else(|| val.pointer("/originalimage/source"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with("http"))
            .map(str::to_string);
    }

    let ttl = if found.is_some() { 604_800 } else { 3600 };
    state
        .valkey
        .set_json(
            &cache_key,
            &Value::String(found.clone().unwrap_or_default()),
            ttl,
        )
        .await;
    found
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn market_activate(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = check_route_limiter(&state.limiters.activate, &headers) {
        return resp;
    }
    let Some(slug) = json_str(&body, "slug") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "slug and deadline required" }),
        );
    };
    let Some(deadline) = body.get("deadline").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    }) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "slug and deadline required" }),
        );
    };

    match arc::fetch_gamma_market_by_slug(&state, &slug).await {
        Ok(Some(pm)) => {
            if arc::is_stale_gamma_market(&pm, &slug, epoch_ms() / 1000) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "Invalid market slug: Market is closed, expired, or resolved" }),
                );
            }
        }
        Ok(None) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "Invalid market slug: Not found on Polymarket" }),
            );
        }
        Err(_) => {}
    }

    match arc::get_or_deploy_market(&state, &slug, deadline).await {
        Ok(addr) => json_response(StatusCode::OK, &json!({ "contractAddress": addr })),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn markets_create(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/markets/create") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(question) = json_str(&body, "question") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId, question and deadline required" }),
        );
    };
    let Some(deadline) = body.get("deadline").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    }) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId, question and deadline required" }),
        );
    };

    let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "User wallet not found" }),
        );
    };
    let info = circle::get_wallet_info(&state, &wid).await;
    let bal = info.usdc_balance.parse::<f64>().unwrap_or(0.0);
    if bal < 10.0 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "error": format!("Insufficient balance to create a market. Locked initial funding requires 10.00 USDC. Your balance is ${bal:.2}.")
            }),
        );
    }

    let Some(admin_addr) = arc::admin_address() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Treasury address not configured" }),
        );
    };
    let Ok((tx_id, _)) = circle::create_transfer_tx(
        &state,
        &wid,
        arc::USDC_ADDRESS,
        &admin_addr,
        vec!["10.000000".to_string()],
    )
    .await
    else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "Failed to process initial funding transfer" }),
        );
    };

    let mut transfer_ok = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Ok(st) = circle::get_transaction(&state, &tx_id).await {
            let s = st
                .pointer("/data/transaction/state")
                .and_then(Value::as_str);
            if s == Some("COMPLETE") {
                transfer_ok = true;
                break;
            }
            if matches!(s, Some("FAILED" | "DENIED" | "CANCELLED")) {
                break;
            }
        }
    }
    if !transfer_ok {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "Failed to process initial funding transfer" }),
        );
    }

    let clean: String = question
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = format!("user-{}-{}", clean.trim_matches('-'), epoch_ms());
    let contract_address = match arc::get_or_deploy_market(&state, &slug, deadline).await {
        Ok(a) => a,
        Err(e) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    };

    let desc = json_str(&body, "description").unwrap_or_default();
    let cat = json_str(&body, "category").unwrap_or_else(|| "General".to_string());
    let img = format!("https://api.dicebear.com/7.x/identicon/png?size=128&seed={slug}");

    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "UPDATE deployed_markets SET is_user_created = true, creator_id = $1, title = $2, description = $3, category = $4, image_url = $5 WHERE slug = $6",
        )
        .bind(&user.user_id)
        .bind(&question)
        .bind(&desc)
        .bind(&cat)
        .bind(&img)
        .bind(&slug)
        .execute(pool)
        .await;
    }

    state.emit_event(
        events::MARKET_CREATED,
        json!({
            "slug": slug,
            "contract_address": contract_address,
            "deadline": deadline,
            "title": question,
            "description": desc,
            "category": cat,
            "image_url": img,
            "is_user_created": true,
            "creator_id": user.user_id,
            "resolved": false,
            "outcome": false,
        }),
    );

    json_response(
        StatusCode::OK,
        &json!({ "slug": slug, "contractAddress": contract_address }),
    )
}

async fn markets_create_from_news(
    Extension(state): Extension<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Response {
    let title = json_str(&body, "title").unwrap_or_default();
    if title.len() < 5 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "Valid news title is required" }),
        );
    }
    let clean_slug: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(60)
        .collect();
    let now_s = (epoch_ms() / 1000).to_string();
    let suffix = &now_s[now_s.len().saturating_sub(4)..];
    let question = if title.ends_with('?') {
        title.clone()
    } else if title.to_lowercase().starts_with("will") {
        format!("{title}?")
    } else {
        format!("Will {title}?")
    };

    let market_spec = json!({
        "slug": format!("news-{clean_slug}-{suffix}"),
        "question": question,
        "description": json_str(&body, "summary").unwrap_or_else(|| "Autonomous market created from verified breaking news.".to_string()),
        "category": json_str(&body, "category").unwrap_or_else(|| "AI & Tech".to_string()),
        "sourceUrl": json_str(&body, "sourceUrl").unwrap_or_else(|| "https://news.google.com".to_string()),
        "creator": json_str(&body, "creator").unwrap_or_else(|| "Sage 🧠".to_string()),
        "creatorType": "agent",
        "initialProbability": 0.5,
        "initialLiquidityUsdc": 5.0,
        "status": "ACTIVE",
    });
    {
        let mut guard = state.news_candidates.write().await;
        guard.insert(0, market_spec.clone());
        guard.truncate(50);
    }

    json_response(
        StatusCode::CREATED,
        &json!({
            "ok": true,
            "market": market_spec,
            "message": "Autonomous market candidate synthesized successfully",
        }),
    )
}

async fn market_info(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<SlugQuery>,
) -> Response {
    let Some(slug) = q.slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "slug required" }),
        );
    };
    let Some(cached) = state.puls_cache.market_by_slug(slug) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Market not deployed" }),
        );
    };
    let contract_addr = cached
        .get("contract_address")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Ok(info) = arc::get_market_info_cached(&state, contract_addr).await else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "Failed to read market info" }),
        );
    };
    let py = (info.yes_outstanding as f64) / 1_000_000.0;
    let pn = (info.no_outstanding as f64) / 1_000_000.0;
    let max_q = py.max(pn);
    let ey = ((py - max_q) / 10.0).exp();
    let en = ((pn - max_q) / 10.0).exp();
    let yes_p = ey / (ey + en);
    let no_p = en / (ey + en);

    json_response(
        StatusCode::OK,
        &json!({
            "contractAddress": contract_addr,
            "question": slug,
            "deadline": info.deadline,
            "resolved": info.resolved,
            "outcome": info.outcome,
            "poolYes": py,
            "poolNo": pn,
            "yesPrice": (yes_p * 10000.0).round() / 10000.0,
            "noPrice": (no_p * 10000.0).round() / 10000.0,
            "totalVolume": py + pn,
        }),
    )
}

async fn market_resolution_status(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<SlugQuery>,
) -> Response {
    let Some(slug) = q.slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "slug required" }),
        );
    };
    let cached = state.puls_cache.market_by_slug(slug);
    let ca = cached
        .as_ref()
        .and_then(|c| c.get("contract_address").and_then(Value::as_str))
        .unwrap_or("");
    let mut resolved = cached
        .as_ref()
        .and_then(|c| c.get("resolved").and_then(Value::as_bool))
        .unwrap_or(false);
    let mut outcome = cached
        .as_ref()
        .and_then(|c| c.get("outcome").cloned())
        .unwrap_or(Value::Null);
    if !resolved
        && !ca.is_empty()
        && let Ok(info) = arc::get_market_info_cached(&state, ca).await
        && info.resolved
    {
        resolved = true;
        outcome = Value::Bool(info.outcome);
        if let Some(pool) = state.pg.as_ref() {
            let _ = sqlx::query(
                "UPDATE deployed_markets SET resolved = true, outcome = $1 WHERE slug = $2",
            )
            .bind(info.outcome)
            .bind(slug)
            .execute(pool)
            .await;
        }
        state.emit_event(
            events::MARKET_RESOLVED,
            json!({ "slug": slug, "outcome": info.outcome }),
        );
    }
    json_response(
        StatusCode::OK,
        &json!({
            "slug": slug,
            "contractAddress": cached.as_ref().and_then(|c| c.get("contract_address").cloned()).unwrap_or(Value::Null),
            "resolved": resolved,
            "outcome": outcome,
            "mode": "direct",
        }),
    )
}

async fn market_price_history(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<SlugQuery>,
) -> Response {
    let clob_token = q
        .clob_token_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .map(str::to_string);

    if let Some(token_id) = clob_token {
        let ck = format!("v1:clob:hist:{token_id}");
        let st = Arc::clone(&state);
        let slug_opt = q.slug.clone().unwrap_or_default();
        let wire = state
            .valkey
            .get_or_swr_wire_if(
                &ck,
                300,
                1800,
                |v| v.get("points").and_then(Value::as_array).is_some_and(|a| !a.is_empty()),
                move || async move {
                    let url = format!(
                        "https://clob.polymarket.com/prices-history?market={token_id}&interval=1d&fidelity=60"
                    );
                    let mut points: Vec<Value> = Vec::new();
                    if let Ok(resp) = st
                        .http
                        .get(&url)
                        .timeout(Duration::from_secs(6))
                        .send()
                        .await
                        && resp.status().is_success()
                        && let Ok(val) = resp.json::<Value>().await
                        && let Some(hist) = val.get("history").and_then(Value::as_array)
                    {
                        for item in hist {
                            if let Some(p) = item.get("p").and_then(Value::as_f64) {
                                let t = item.get("t").and_then(Value::as_i64).unwrap_or(0);
                                points.push(json!({
                                    "t": t,
                                    "yesPrice": p.clamp(0.0, 1.0),
                                }));
                            }
                        }
                    }
                    json!({
                        "slug": slug_opt,
                        "clobTokenId": token_id,
                        "points": points,
                    })
                },
            )
            .await;
        return json_response_wire(StatusCode::OK, &wire);
    }

    let Some(slug) = q.slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "slug required" }),
        );
    };
    let hours = q.hours.unwrap_or(168).clamp(1, 24 * 90);
    let Some(cached) = state.puls_cache.market_by_slug(slug) else {
        return json_response(
            StatusCode::OK,
            &json!({ "slug": slug, "contractAddress": Value::Null, "hours": hours, "points": [] }),
        );
    };
    let ca = cached
        .get("contract_address")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ck = format!("v1:mkt:hist:{slug}:{hours}");
    let slug_owned = slug.to_string();
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire(&ck, 30, 300, move || async move {
            let since = chrono::Utc::now() - chrono::Duration::hours(hours);
            let mut points: Vec<Value> = Vec::new();
            if let Some(pool) = st.pg.as_ref()
                && let Ok(rows) = sqlx::query_as::<
                    _,
                    (
                        String,
                        Option<f64>,
                        Option<f64>,
                        chrono::DateTime<chrono::Utc>,
                    ),
                >(
                    "SELECT side, entry_price::float8, usdc_amount::float8, created_at \
                     FROM trades WHERE market_id = $1 AND state = 'COMPLETE' AND created_at >= $2 \
                     ORDER BY created_at ASC LIMIT 2000",
                )
                .bind(&ca)
                .bind(since)
                .fetch_all(pool)
                .await
            {
                for (side, ep, amt, created_at) in rows {
                    if let Some(p) = ep {
                        let yes_price = if side == "NO" { 1.0 - p } else { p }.clamp(0.0, 1.0);
                        points.push(json!({
                            "t": created_at.timestamp(),
                            "yesPrice": yes_price,
                            "volume": amt.unwrap_or(0.0),
                        }));
                    }
                }
            }
            json!({ "slug": slug_owned, "contractAddress": ca, "hours": hours, "points": points })
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

async fn market_resolve(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/market/resolve") {
        return json_response(st, &err);
    }
    if !auth::is_admin(&user.user_id) {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "Forbidden: Admin privileges required" }),
        );
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(slug) = json_str(&body, "slug") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId, slug and outcome required" }),
        );
    };
    let Some(outcome) = body.get("outcome").and_then(Value::as_bool) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId, slug and outcome required" }),
        );
    };
    let Some(cached) = state.puls_cache.market_by_slug(&slug) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Market contract not deployed" }),
        );
    };
    let ca = cached
        .get("contract_address")
        .and_then(Value::as_str)
        .unwrap_or("");
    if ca.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Market contract address missing" }),
        );
    }
    if let Ok(info) = arc::get_market_info_cached(&state, ca).await {
        if info.resolved {
            if let Some(pool) = state.pg.as_ref() {
                let _ = sqlx::query(
                    "UPDATE deployed_markets SET resolved = true, outcome = $1 WHERE slug = $2",
                )
                .bind(info.outcome)
                .bind(&slug)
                .execute(pool)
                .await;
            }
            state.emit_event(
                events::MARKET_RESOLVED,
                json!({ "slug": slug, "outcome": info.outcome }),
            );
            state.valkey.mark_stale_prefix("v1:markets:");
            return json_response(
                StatusCode::OK,
                &json!({ "ok": true, "alreadyResolved": true, "slug": slug, "outcome": info.outcome }),
            );
        }
        let now_sec = (epoch_ms() / 1000).max(0) as u64;
        if now_sec < info.deadline {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "Market deadline has not elapsed yet", "deadline": info.deadline, "now": now_sec }),
            );
        }
    }

    match arc::resolve_market_onchain(ca, outcome).await {
        Ok(tx_hash) => {
            if let Some(pool) = state.pg.as_ref() {
                let _ = sqlx::query(
                    "UPDATE deployed_markets SET resolved = true, outcome = $1 WHERE slug = $2",
                )
                .bind(outcome)
                .bind(&slug)
                .execute(pool)
                .await;
            }
            state.market_info_cache.invalidate(&ca.to_lowercase()).await;
            state.emit_event(
                events::MARKET_RESOLVED,
                json!({ "slug": slug, "outcome": outcome, "txHash": tx_hash }),
            );
            state.valkey.mark_stale_prefix("v1:markets:");
            json_response(
                StatusCode::OK,
                &json!({ "ok": true, "txHash": tx_hash, "state": "COMPLETE", "slug": slug, "outcome": outcome }),
            )
        }
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

pub(crate) async fn save_trade_row(state: &AppState, user_id: &str, trade: Value) -> Option<Value> {
    if let Some(pool) = state.pg.as_ref() {
        let tx_id = trade.get("tx_id").and_then(Value::as_str).unwrap_or("");
        let side = trade.get("side").and_then(Value::as_str).unwrap_or("");
        let usdc_amount = trade
            .get("usdc_amount")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let entry_price = trade
            .get("entry_price")
            .and_then(Value::as_f64)
            .unwrap_or(0.5);
        let question = trade
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("Prediction Market");
        let market_id = trade.get("market_id").and_then(Value::as_str).unwrap_or("");
        let st = trade
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("INITIATED");
        let tx_hash = trade.get("tx_hash").and_then(Value::as_str);

        if let Ok(row) = sqlx::query(
            "INSERT INTO trades (user_id, tx_id, side, usdc_amount, entry_price, question, market_id, state, tx_hash) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING *",
        )
        .bind(user_id)
        .bind(tx_id)
        .bind(side)
        .bind(usdc_amount)
        .bind(entry_price)
        .bind(question)
        .bind(market_id)
        .bind(st)
        .bind(tx_hash)
        .fetch_one(pool)
        .await
        {
            let json_row = crate::db::pg_row_to_json(&row);
            let base_uid = user_id.strip_prefix("agent_").unwrap_or(user_id);
            state.portfolio_cache.invalidate(base_uid).await;
            state.portfolio_cache.invalidate(user_id).await;
            state.emit_event(events::TRADE_CREATED, json_row.clone());
            if st == "COMPLETE" {
                state.emit_event(events::TRADE_COMPLETE, json_row.clone());
            }
            return Some(json_row);
        }
    }
    None
}

async fn trade_buy(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = check_route_limiter(&state.limiters.trade, &headers) {
        return resp;
    }
    let body_uid = json_str(&body, "userId");
    let user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/trade/buy") {
        return json_response(st, &err);
    }

    let side = json_str(&body, "side").unwrap_or_default();
    let slug = json_str(&body, "slug").unwrap_or_default();
    let question = json_str(&body, "question").unwrap_or_else(|| "Prediction Market".to_string());
    let amount = json_f64(&body, "usdcAmount").unwrap_or(0.0);
    let deadline = body
        .get("deadline")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);

    if side.is_empty() || slug.is_empty() || deadline == 0 || amount == 0.0 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Missing fields" }),
        );
    }
    if (deadline as i64) * 1000 < epoch_ms() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "This market has closed — pick another one." }),
        );
    }
    if !amount.is_finite() || amount <= 0.0 || amount > 1000.0 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid trade amount. Must be between $0.01 and $1000." }),
        );
    }

    let is_agent_buy = json_str(&body, "owner").as_deref() == Some("agent");
    let wallet_owner = if is_agent_buy {
        format!("agent_{}", user.user_id)
    } else {
        user.user_id.clone()
    };
    let Some(wid) = circle::get_wallet_id(&state, &wallet_owner).await else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "No wallet" }));
    };
    let ca = match arc::get_or_deploy_market(&state, &slug, deadline).await {
        Ok(c) => c,
        Err(e) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    };

    let info = circle::get_wallet_info(&state, &wid).await;
    let bal = info.usdc_balance.parse::<f64>().unwrap_or(0.0);
    if bal < amount {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "error": format!("Insufficient USDC. Balance: ${}, Need: ${:.2}.", info.usdc_balance, amount)
            }),
        );
    }

    // Ensure USDC approval >= 1e12 micro-units
    if !info.address.is_empty() {
        let allowance = arc::read_allowance(&state, &info.address, &ca)
            .await
            .unwrap_or_default();
        if allowance < alloy::primitives::U256::from(1_000_000_000_000u64) {
            let max_str = alloy::primitives::U256::MAX.to_string();
            if let Ok((approve_tx_id, _)) = circle::create_contract_execution_tx(
                &state,
                &wid,
                arc::USDC_ADDRESS,
                "approve(address,uint256)",
                vec![json!(ca), json!(max_str)],
            )
            .await
            {
                for _ in 0..20 {
                    if let Ok(tx) = circle::get_transaction(&state, &approve_tx_id).await {
                        let s = tx
                            .pointer("/data/transaction/state")
                            .and_then(Value::as_str);
                        if matches!(s, Some("COMPLETE" | "CONFIRMED")) {
                            state
                                .allowance_cache
                                .invalidate(&format!("{}:{}", info.address.to_lowercase(), ca.to_lowercase()))
                                .await;
                            break;
                        }
                        if matches!(s, Some("FAILED" | "DENIED" | "CANCELLED")) {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    let is_yes = side == "YES";
    let micro = ((amount * 1_000_000.0).round() as u128).to_string();
    let fn_sig = if is_yes {
        "buyYes(uint256)"
    } else {
        "buyNo(uint256)"
    };
    let (tx_id, tx_state) =
        match circle::create_contract_execution_tx(&state, &wid, &ca, fn_sig, vec![json!(micro)])
            .await
        {
            Ok(res) => res,
            Err(e) => {
                return json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e }));
            }
        };

    let ep = clamp_price(body.get("entryPrice"));
    save_trade_row(
        &state,
        &wallet_owner,
        json!({
            "tx_id": tx_id,
            "side": side,
            "usdc_amount": amount,
            "entry_price": ep,
            "question": question,
            "market_id": ca,
            "state": "INITIATED",
        }),
    )
    .await;

    json_response(
        StatusCode::OK,
        &json!({ "txId": tx_id, "state": tx_state, "side": side, "balance": info.usdc_balance }),
    )
}

async fn trade_sell(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = check_route_limiter(&state.limiters.trade, &headers) {
        return resp;
    }
    let body_uid = json_str(&body, "userId");
    let user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/trade/sell") {
        return json_response(st, &err);
    }

    let side = json_str(&body, "side")
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    let shares = json_f64(&body, "shares").unwrap_or(0.0);
    if (side != "YES" && side != "NO") || !shares.is_finite() || shares <= 0.0 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Missing or invalid fields (side YES/NO and positive shares required)" }),
        );
    }
    let is_agent_pos = json_str(&body, "owner").as_deref() == Some("agent");
    let wallet_owner = if is_agent_pos {
        format!("agent_{}", user.user_id)
    } else {
        user.user_id.clone()
    };
    let Some(wid) = circle::get_wallet_id(&state, &wallet_owner).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": if is_agent_pos { "No agent wallet" } else { "No wallet" } }),
        );
    };
    let wallet_info = circle::get_wallet_info(&state, &wid).await;

    let ca = json_str(&body, "contractAddress")
        .filter(|c| c.starts_with("0x") && c.len() == 42)
        .or_else(|| {
            json_str(&body, "slug")
                .and_then(|s| state.puls_cache.market_by_slug(&s))
                .and_then(|m| json_str(&m, "contract_address"))
        });
    let Some(contract_address) = ca else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Market contract not deployed" }),
        );
    };

    // Free on-chain + PulsCache pre-flight check before hitting Circle (prevents silent ESTIMATION_ERROR FAILED txs)
    let now_sec = (epoch_ms() / 1000) as u64;
    let cached_mkt = state.puls_cache.market_by_contract(&contract_address);
    let body_deadline = body
        .get("deadline")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    let mut pre_resolved = cached_mkt
        .as_ref()
        .and_then(|c| c.get("resolved").and_then(Value::as_bool))
        .unwrap_or(false);
    let mut pre_deadline = cached_mkt
        .as_ref()
        .and_then(|c| c.get("deadline"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    if pre_deadline == 0 {
        pre_deadline = body_deadline;
    }
    if let Ok(minfo) = arc::get_market_info_cached(&state, &contract_address).await {
        pre_resolved = pre_resolved || minfo.resolved;
        if minfo.deadline > 0 {
            pre_deadline = minfo.deadline;
        }
    }
    if pre_resolved {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Market is already resolved — please use Claim Winnings instead." }),
        );
    }
    if pre_deadline > 0 && pre_deadline <= now_sec {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "This market passed its deadline and is closed for trading while awaiting resolution." }),
        );
    }

    let is_yes = side == "YES";
    let mut micro = (shares * 1_000_000.0).round() as u128;
    if micro == 0 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Shares amount too small to sell." }),
        );
    }

    if !wallet_info.address.is_empty()
        && let Ok(pos) = arc::get_user_position(&state, &contract_address, &wallet_info.address).await
    {
        if pos.claimed {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "Position already claimed." }),
            );
        }
        let held = if is_yes { pos.yes_shares } else { pos.no_shares };
        if held == 0 {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "error": if is_agent_pos {
                        format!("Agent wallet holds 0 {side} shares on this market.")
                    } else {
                        format!("You hold 0 {side} shares on this market.")
                    }
                }),
            );
        }
        if micro > held {
            // Clamp minor decimal/MAX rounding drift (<= 0.002 shares) to exact held balance
            if micro - held <= 2_000 {
                micro = held;
            } else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": format!(
                            "Requested {:.6} shares exceeds your on-chain balance ({:.6} {side}).",
                            shares,
                            (held as f64) / 1_000_000.0
                        )
                    }),
                );
            }
        }
    }

    match arc::quote_sell_usdc(&state, &contract_address, is_yes, micro).await {
        Ok(Some(0)) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "Sell amount too small (estimated payout < $0.000001). Increase shares to sell." }),
            );
        }
        Err(reason) if reason.to_lowercase().contains("revert") || reason.to_lowercase().contains("closed") || reason.to_lowercase().contains("insufficient") => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": format!("Cannot sell on-chain right now: {reason}") }),
            );
        }
        _ => {}
    }

    let fn_sig = if is_yes {
        "sellYes(uint256)"
    } else {
        "sellNo(uint256)"
    };
    let (tx_id, tx_state) = match circle::create_contract_execution_tx(
        &state,
        &wid,
        &contract_address,
        fn_sig,
        vec![json!(micro.to_string())],
    )
    .await
    {
        Ok(res) => res,
        Err(e) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    };

    let ep = clamp_price(body.get("entryPrice"));
    let sold_shares = (micro as f64) / 1_000_000.0;
    let trade_owner_uid = if is_agent_pos {
        &wallet_owner
    } else {
        &user.user_id
    };
    save_trade_row(
        &state,
        trade_owner_uid,
        json!({
            "tx_id": tx_id,
            "side": side,
            "usdc_amount": -(sold_shares * ep),
            "entry_price": ep,
            "question": json_str(&body, "question").unwrap_or_else(|| "Prediction Market".to_string()),
            "market_id": contract_address,
            "state": "INITIATED",
        }),
    )
    .await;
    state.balance_cache.invalidate(&wallet_info.address).await;

    json_response(
        StatusCode::OK,
        &json!({ "txId": tx_id, "state": tx_state, "side": side, "sharesSold": sold_shares }),
    )
}

async fn trade_claim(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/trade/claim") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let ca = json_str(&body, "contractAddress")
        .filter(|c| c.starts_with("0x") && c.len() == 42)
        .or_else(|| {
            json_str(&body, "slug")
                .and_then(|s| state.puls_cache.market_by_slug(&s))
                .and_then(|m| json_str(&m, "contract_address"))
        });
    let Some(contract_address) = ca else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Market contract not deployed" }),
        );
    };

    let mut wallets = Vec::new();
    if let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await {
        let info = circle::get_wallet_info(&state, &wid).await;
        if !info.address.is_empty() {
            wallets.push((wid, info.address, false));
        }
    }
    let agent_uid = format!("agent_{}", user.user_id);
    if let Some(wid) = circle::get_wallet_id(&state, &agent_uid).await {
        let info = circle::get_wallet_info(&state, &wid).await;
        if !info.address.is_empty() {
            wallets.push((wid, info.address, true));
        }
    }
    if wallets.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "No wallets found" }),
        );
    }

    let mut claimed = Vec::new();
    for (wid, addr, is_agent) in wallets {
        let Ok(info) = arc::get_market_info_cached(&state, &contract_address).await else {
            continue;
        };
        let Ok(pos) = arc::get_user_position(&state, &contract_address, &addr).await else {
            continue;
        };
        if !info.resolved || pos.claimed {
            continue;
        }
        let yes = (pos.yes_shares as f64) / 1e6;
        let no = (pos.no_shares as f64) / 1e6;
        let won = if info.outcome {
            yes > 0.0001
        } else {
            no > 0.0001
        };
        if !won {
            continue;
        }
        if let Ok((tx_id, tx_st)) =
            circle::create_contract_execution_tx(&state, &wid, &contract_address, "claim()", vec![])
                .await
        {
            let uid_target = if is_agent { &agent_uid } else { &user.user_id };
            save_trade_row(
                &state,
                uid_target,
                json!({
                    "market_id": contract_address,
                    "side": "CLAIM",
                    "usdc_amount": 0,
                    "tx_id": tx_id,
                    "state": tx_st,
                }),
            )
            .await;
            claimed.push(json!({ "txId": tx_id, "state": tx_st, "walletId": wid }));
        }
    }

    if let Some(first) = claimed.first().cloned() {
        json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "claimed": claimed.len(),
                "items": claimed,
                "txId": first.get("txId"),
                "state": first.get("state"),
            }),
        )
    } else {
        json_response(
            StatusCode::OK,
            &json!({ "ok": false, "claimed": 0, "error": "No claimable positions found for this market." }),
        )
    }
}

async fn trade_claim_all(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/trade/claim-all") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let mut wallets = Vec::new();
    if let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await {
        let info = circle::get_wallet_info(&state, &wid).await;
        if !info.address.is_empty() {
            wallets.push((wid, info.address, false));
        }
    }
    let agent_uid = format!("agent_{}", user.user_id);
    if let Some(wid) = circle::get_wallet_id(&state, &agent_uid).await {
        let info = circle::get_wallet_info(&state, &wid).await;
        if !info.address.is_empty() {
            wallets.push((wid, info.address, true));
        }
    }
    if wallets.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "No wallets found" }),
        );
    }

    let mut market_ids = HashSet::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT market_id FROM trades WHERE user_id IN ($1, $2) AND state = 'COMPLETE' AND market_id LIKE '0x%' LIMIT 200",
        )
        .bind(&user.user_id)
        .bind(&agent_uid)
        .fetch_all(pool)
        .await
    {
        for m in rows {
            market_ids.insert(m);
        }
    }

    let started = Instant::now();
    let mut claimed = Vec::new();
    for m in market_ids {
        if started.elapsed() > Duration::from_secs(22) {
            break;
        }
        let Ok(info) = arc::get_market_info_cached(&state, &m).await else {
            continue;
        };
        if !info.resolved {
            continue;
        }
        for (wid, addr, is_agent) in &wallets {
            let Ok(pos) = arc::get_user_position(&state, &m, addr).await else {
                continue;
            };
            if pos.claimed {
                continue;
            }
            let yes = (pos.yes_shares as f64) / 1e6;
            let no = (pos.no_shares as f64) / 1e6;
            let won = if info.outcome {
                yes > 0.0001
            } else {
                no > 0.0001
            };
            if !won {
                continue;
            }
            if let Ok((tx_id, tx_st)) =
                circle::create_contract_execution_tx(&state, wid, &m, "claim()", vec![]).await
            {
                let uid_target = if *is_agent { &agent_uid } else { &user.user_id };
                save_trade_row(
                    &state,
                    uid_target,
                    json!({
                        "market_id": m,
                        "side": "CLAIM",
                        "usdc_amount": 0,
                        "tx_id": tx_id,
                        "state": tx_st,
                    }),
                )
                .await;
                claimed.push(json!({ "market": m, "txId": tx_id, "walletId": wid }));
            }
        }
    }

    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "claimed": claimed.len(), "items": claimed }),
    )
}

async fn trade_status(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<TxStatusQuery>,
) -> Response {
    let Some(tx_id) = q.tx_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "txId required" }),
        );
    };

    if tx_id.starts_with("0x") {
        let norm = arc::normalize_tx_hash(tx_id);
        if let Ok(Some(receipt)) = arc::get_transaction_receipt(&state, &norm).await {
            let ok = receipt.get("status").and_then(Value::as_str) == Some("0x1");
            return json_response(
                StatusCode::OK,
                &json!({
                    "txId": norm,
                    "state": if ok { "COMPLETE" } else { "FAILED" },
                    "txHash": norm,
                }),
            );
        }
        return json_response(
            StatusCode::OK,
            &json!({ "txId": norm, "state": "INITIATED", "txHash": norm }),
        );
    }

    match circle::get_transaction(&state, tx_id).await {
        Ok(res) => {
            let st = res
                .pointer("/data/transaction/state")
                .and_then(Value::as_str)
                .unwrap_or("INITIATED");
            let tx_hash = res
                .pointer("/data/transaction/txHash")
                .and_then(Value::as_str)
                .map(str::to_string);
            let error_reason = res
                .pointer("/data/transaction/errorReason")
                .and_then(Value::as_str)
                .map(str::to_string);
            let error_details = res
                .pointer("/data/transaction/errorDetails")
                .and_then(Value::as_str)
                .map(str::to_string);
            if st != "INITIATED"
                && let Some(pool) = state.pg.as_ref()
            {
                let _ = sqlx::query(
                    "UPDATE trades SET state = $1, tx_hash = COALESCE($2, tx_hash) WHERE tx_id = $3",
                )
                .bind(st)
                .bind(tx_hash.as_deref())
                .bind(tx_id)
                .execute(pool)
                .await;
                if matches!(st, "COMPLETE" | "FAILED" | "DENIED" | "CANCELLED") {
                    state.portfolio_cache.clear_if_over(0).await;
                }
            }
            json_response(
                StatusCode::OK,
                &json!({
                    "txId": res.pointer("/data/id").and_then(Value::as_str).unwrap_or(tx_id),
                    "state": st,
                    "txHash": tx_hash,
                    "errorReason": error_reason,
                    "errorDetails": error_details,
                }),
            )
        }
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn trade_save_external(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = check_route_limiter(&state.limiters.trade, &headers) {
        return resp;
    }
    let user_id = json_str(&body, "userId").unwrap_or_default();
    let side = json_str(&body, "side").unwrap_or_default();
    let question = json_str(&body, "question").unwrap_or_default();
    let tx_hash = json_str(&body, "txHash").unwrap_or_default();
    let market_id = json_str(&body, "marketId");
    let usdc_amount = json_f64(&body, "usdcAmount").unwrap_or(0.0);
    let entry_price = clamp_price(body.get("entryPrice"));

    if user_id.is_empty()
        || side.is_empty()
        || question.is_empty()
        || tx_hash.is_empty()
        || usdc_amount == 0.0
    {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Missing required parameters" }),
        );
    }

    let norm_hash = arc::normalize_tx_hash(&tx_hash);
    let receipt = match arc::get_transaction_receipt(&state, &norm_hash).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "Transaction receipt not found on-chain" }),
            );
        }
        Err(e) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": format!("On-chain verification failed: {e}") }),
            );
        }
    };

    if receipt.get("status").and_then(Value::as_str) != Some("0x1") {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Transaction failed on-chain" }),
        );
    }
    let from = receipt
        .get("from")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let expected = user_id.trim_start_matches("eth_").to_lowercase();
    if from != expected {
        return json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "Forbidden: Transaction sender mismatch" }),
        );
    }
    if let Some(ref mid) = market_id {
        let to = receipt
            .get("to")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if to != mid.to_lowercase() {
            return json_response(
                StatusCode::FORBIDDEN,
                &json!({ "error": "Forbidden: Market address mismatch" }),
            );
        }
    }

    save_trade_row(
        &state,
        &user_id,
        json!({
            "tx_id": format!("ext_{}", epoch_ms()),
            "side": side,
            "usdc_amount": usdc_amount,
            "entry_price": entry_price,
            "question": question,
            "market_id": market_id.unwrap_or_default(),
            "state": "COMPLETE",
            "tx_hash": norm_hash,
        }),
    )
    .await;

    let norm_uid = if user_id.starts_with("eth_") {
        user_id
    } else {
        format!("eth_{from}")
    };
    circle::save_wallet(&state, &norm_uid, &format!("ext_{from}"), Some(&from)).await;
    state.leaderboard_cache.clear_if_over(0).await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn trade_claim_external(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = check_route_limiter(&state.limiters.trade, &headers) {
        return resp;
    }
    let user_id = json_str(&body, "userId").unwrap_or_default();
    let tx_hash = json_str(&body, "txHash").unwrap_or_default();
    let market_id = json_str(&body, "marketId").unwrap_or_default();
    if user_id.is_empty() || tx_hash.is_empty() || market_id.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Missing required parameters" }),
        );
    }
    let norm = arc::normalize_tx_hash(&tx_hash);
    match arc::get_transaction_receipt(&state, &norm).await {
        Ok(Some(r)) => {
            if r.get("status").and_then(Value::as_str) != Some("0x1") {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "Transaction failed on-chain" }),
                );
            }
            let from = r
                .get("from")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let expected = user_id.trim_start_matches("eth_").to_lowercase();
            if from != expected {
                return json_response(
                    StatusCode::FORBIDDEN,
                    &json!({ "error": "Sender mismatch" }),
                );
            }
            let to = r
                .get("to")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if to != market_id.to_lowercase() {
                return json_response(
                    StatusCode::FORBIDDEN,
                    &json!({ "error": "Market mismatch" }),
                );
            }
        }
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "Transaction not found on-chain" }),
            );
        }
    }

    save_trade_row(
        &state,
        &user_id,
        json!({
            "tx_id": format!("ext_{}", epoch_ms()),
            "side": "CLAIM",
            "usdc_amount": 0,
            "entry_price": 0,
            "question": "Claim Winnings (MetaMask)",
            "market_id": market_id,
            "state": "COMPLETE",
            "tx_hash": norm,
        }),
    )
    .await;
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn trade_recent(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<RecentTradesQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    let q_clean = q
        .question
        .as_deref()
        .map(|s| {
            s.trim()
                .strip_prefix("Agent:")
                .or_else(|| s.trim().strip_prefix("agent:"))
                .unwrap_or(s.trim())
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty());

    let Some(pool) = state.pg.as_ref() else {
        let mut cached = state.puls_cache.recent_trades(limit as usize);
        cached.reverse();
        if let Some(ref qt) = q_clean {
            let low = qt.to_ascii_lowercase();
            cached.retain(|t| {
                t.get("question")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&low))
            });
        }
        return json_response(StatusCode::OK, &Value::Array(cached));
    };

    if let Some(ref mid) = q.market_id
        && !mid.trim().is_empty()
    {
        let mut ids: Vec<String> = mid
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect();
        for slug in ids.clone() {
            if !slug.starts_with("0x")
                && let Some(m) = state.puls_cache.market_by_slug(&slug)
                && let Some(ca) = m.get("contract_address").and_then(Value::as_str)
            {
                ids.push(ca.to_lowercase());
            }
        }
        let ck = format!("v1:trade:recent:m:{}:{limit}", ids.join(","));
        let st = Arc::clone(&state);
        let arr = state
            .valkey
            .get_or_swr_if(
                &ck,
                5,
                60,
                |v| v.as_array().is_some_and(|a| !a.is_empty()),
                move || async move {
                    let Some(p) = st.pg.as_ref() else {
                        return Value::Array(Vec::new());
                    };
                    if let Ok(rows) = sqlx::query(
                        "SELECT * FROM trades WHERE LOWER(market_id) = ANY($1) ORDER BY created_at DESC LIMIT $2",
                    )
                    .bind(&ids)
                    .bind(limit)
                    .fetch_all(p)
                    .await
                    {
                        Value::Array(rows.iter().map(crate::db::pg_row_to_json).collect())
                    } else {
                        Value::Array(Vec::new())
                    }
                },
            )
            .await;
        return json_response(StatusCode::OK, &arr);
    }

    if let Some(ref qt) = q_clean
        && let Ok(rows) = sqlx::query(
            "SELECT * FROM trades WHERE question ILIKE $1 ORDER BY created_at DESC LIMIT $2",
        )
        .bind(format!("%{}%", qt.chars().take(50).collect::<String>()))
        .bind(limit)
        .fetch_all(pool)
        .await
    {
        let arr: Vec<Value> = rows.iter().map(crate::db::pg_row_to_json).collect();
        return json_response(StatusCode::OK, &Value::Array(arr));
    }

    let mut cached = state.puls_cache.recent_trades(limit as usize);
    if !cached.is_empty() {
        cached.reverse();
        return json_response(StatusCode::OK, &Value::Array(cached));
    }

    let ck = format!("v1:trade:recent:{limit}");
    let st = Arc::clone(&state);
    let arr = state
        .valkey
        .get_or_swr(&ck, 3, 60, move || async move {
            let Some(p) = st.pg.as_ref() else {
                return Value::Array(st.puls_cache.recent_trades(limit as usize));
            };
            match crate::db::fetch_recent_trades(p, limit).await {
                Ok(rows) => Value::Array(rows),
                Err(_) => Value::Array(st.puls_cache.recent_trades(limit as usize)),
            }
        })
        .await;
    json_response(StatusCode::OK, &arr)
}

async fn limit_order_place(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if let Some(resp) = check_route_limiter(&state.limiters.trade, &headers) {
        return resp;
    }
    let body_uid = json_str(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/trade/limit-order") {
        return json_response(st, &err);
    }

    let market_id = json_str(&body, "marketId").unwrap_or_default();
    let slug = json_str(&body, "slug").unwrap_or_default();
    let side = json_str(&body, "side").unwrap_or_default();
    let kind = json_str(&body, "type").unwrap_or_default();
    let target_price = json_f64(&body, "targetPrice");
    if market_id.is_empty()
        || slug.is_empty()
        || side.is_empty()
        || kind.is_empty()
        || target_price.is_none()
    {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Missing required limit order parameters" }),
        );
    }

    let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "User wallet not found" }),
        );
    };
    let usdc_amt = json_f64(&body, "usdcAmount").unwrap_or(0.0);
    let shares_amt = json_f64(&body, "shares").unwrap_or(0.0);
    if kind == "BUY" {
        let info = circle::get_wallet_info(&state, &wid).await;
        let bal = info.usdc_balance.parse::<f64>().unwrap_or(0.0);
        if bal < usdc_amt {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({
                    "error": format!("Insufficient USDC. Balance: ${bal:.2}, Need: ${usdc_amt:.2}.")
                }),
            );
        }
    }

    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    match sqlx::query(
        "INSERT INTO limit_orders (user_id, market_id, slug, side, type, usdc_amount, shares, target_price, status) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'PENDING') RETURNING *",
    )
    .bind(&user.user_id)
    .bind(&market_id)
    .bind(&slug)
    .bind(&side)
    .bind(&kind)
    .bind(if kind == "BUY" { usdc_amt } else { 0.0 })
    .bind(if kind == "SELL" { shares_amt } else { 0.0 })
    .bind(target_price.unwrap_or(0.5))
    .fetch_one(pool)
    .await
    {
        Ok(row) => {
            let out = crate::db::pg_row_to_json(&row);
            state.emit_event(events::ORDER_LIMIT_PLACED, out.clone());
            json_response(StatusCode::OK, &out)
        }
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": e.to_string() }),
        ),
    }
}

async fn limit_orders_list(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        q.user_id.as_deref(),
        None,
        q.auth_token.as_deref(),
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/trade/limit-orders") {
        return json_response(st, &err);
    }

    let Some(pool) = state.pg.as_ref() else {
        return json_response(StatusCode::OK, &json!({ "orders": [] }));
    };
    match sqlx::query(
        "SELECT * FROM limit_orders WHERE user_id = $1 ORDER BY created_at DESC LIMIT 100",
    )
    .bind(&user.user_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => {
            let orders: Vec<Value> = rows.iter().map(crate::db::pg_row_to_json).collect();
            json_response(StatusCode::OK, &json!({ "orders": orders }))
        }
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": e.to_string() }),
        ),
    }
}

async fn limit_order_cancel(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/trade/limit-order/cancel") {
        return json_response(st, &err);
    }
    let Some(order_id) = json_str(&body, "orderId").or_else(|| {
        body.get("orderId")
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
    }) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId and orderId required" }),
        );
    };
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };
    let _ = sqlx::query(
        "UPDATE limit_orders SET status = 'CANCELLED' WHERE id::text = $1 AND user_id = $2",
    )
    .bind(&order_id)
    .bind(&user.user_id)
    .execute(pool)
    .await;
    state.emit_event(events::ORDER_LIMIT_CANCELLED, json!({ "id": order_id }));
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn portfolio_get(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, q.user_id.as_deref(), None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let uid = user.user_id;
    let agent_uid = format!("agent_{uid}");

    if let Some(hit) = state.portfolio_cache.get(&uid).await {
        return json_response(StatusCode::OK, &hit);
    }

    // Resolve user & agent wallet addresses concurrently
    let uid_cloned = uid.clone();
    let agent_uid_cloned = agent_uid.clone();
    let st_u = Arc::clone(&state);
    let st_a = Arc::clone(&state);
    let (user_addr, agent_addr) = tokio::join!(
        async move {
            if uid_cloned.starts_with("0x") || uid_cloned.starts_with("eth_0x") {
                Some(uid_cloned.trim_start_matches("eth_").to_string())
            } else if let Some(wid) = circle::get_wallet_id(&st_u, &uid_cloned).await {
                let info = circle::get_wallet_info(&st_u, &wid).await;
                (!info.address.is_empty()).then_some(info.address)
            } else {
                None
            }
        },
        async move {
            if let Some(wid) = circle::get_wallet_id(&st_a, &agent_uid_cloned).await {
                let info = circle::get_wallet_info(&st_a, &wid).await;
                (!info.address.is_empty()).then_some(info.address)
            } else {
                None
            }
        }
    );

    let mut scan_addrs = Vec::new();
    if let Some(a) = &user_addr {
        scan_addrs.push(("user", a.clone()));
    }
    if let Some(a) = &agent_addr {
        scan_addrs.push(("agent", a.clone()));
    }

    let mut rows: Vec<Value> = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(pg_rows) = sqlx::query(
            "SELECT id::text, user_id, market_id, side, usdc_amount::float8, state, question, entry_price::float8, tx_id, tx_hash, created_at \
             FROM trades WHERE user_id IN ($1, $2) ORDER BY created_at DESC LIMIT 3000",
        )
        .bind(&uid)
        .bind(&agent_uid)
        .fetch_all(pool)
        .await
    {
        rows = pg_rows.iter().map(crate::db::pg_row_to_json).collect();
    }

    // Sync up to 6 newest pending Circle transactions concurrently so this load reflects confirmed state
    let mut pending_sync_set = tokio::task::JoinSet::new();
    let mut synced_candidates = 0usize;
    for (idx, r) in rows.iter().enumerate() {
        let st_str = r
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        if matches!(
            st_str.as_str(),
            "COMPLETE" | "FAILED" | "CANCELLED" | "DENIED"
        ) {
            continue;
        }
        let Some(tx_id) = json_str(r, "tx_id") else {
            continue;
        };
        if tx_id.starts_with("ext_") || tx_id.starts_with("0x") {
            continue;
        }
        let st_c = Arc::clone(&state);
        pending_sync_set.spawn(async move {
            let res = circle::get_transaction(&st_c, &tx_id).await.ok()?;
            let new_st = res
                .pointer("/data/transaction/state")
                .and_then(Value::as_str)
                .map(str::to_string)?;
            let new_hash = res
                .pointer("/data/transaction/txHash")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some((idx, tx_id, new_st, new_hash))
        });
        synced_candidates += 1;
        if synced_candidates >= 6 {
            break;
        }
    }
    while let Some(Ok(Some((idx, tx_id, new_st, new_hash)))) = pending_sync_set.join_next().await {
        if let Some(obj) = rows.get_mut(idx).and_then(Value::as_object_mut) {
            let old_st = obj.get("state").and_then(Value::as_str).unwrap_or("");
            if new_st != old_st {
                obj.insert("state".into(), Value::String(new_st.clone()));
                if let Some(ref h) = new_hash {
                    obj.insert("tx_hash".into(), Value::String(h.clone()));
                }
                if let Some(pool) = state.pg.as_ref() {
                    let _ = sqlx::query(
                        "UPDATE trades SET state = $1, tx_hash = COALESCE($2, tx_hash) WHERE tx_id = $3",
                    )
                    .bind(&new_st)
                    .bind(new_hash.as_deref())
                    .bind(&tx_id)
                    .execute(pool)
                    .await;
                }
            }
        }
    }

    let mut unique_markets = Vec::new();
    let mut seen_m = HashSet::new();
    for r in &rows {
        if let Some(mid) = json_str(r, "market_id")
            && mid.starts_with("0x")
            && seen_m.insert(mid.to_lowercase())
        {
            unique_markets.push(mid);
        }
    }

    // Batch ALL getMarketInfo() + getUserPosition() calls concurrently across JSON-RPC batches (<1s for 200+ markets!)
    let mut pos_pairs = Vec::with_capacity(unique_markets.len() * scan_addrs.len().max(1));
    for m in &unique_markets {
        for (_, addr) in &scan_addrs {
            pos_pairs.push((m.clone(), addr.clone()));
        }
    }
    let (info_map, pos_map) = tokio::join!(
        arc::batch_get_market_info(&state, &unique_markets),
        arc::batch_get_user_positions(&state, &pos_pairs),
    );

    let now_sec = (epoch_ms() / 1000) as u64;
    let mut positions = Vec::new();

    for m in unique_markets {
        let m_low = m.to_lowercase();
        let market_info = info_map.get(&m_low);
        let cached_mkt = state.puls_cache.market_by_contract(&m);
        let slug = cached_mkt
            .as_ref()
            .and_then(|c| json_str(c, "slug"))
            .or_else(|| market_info.map(|i| i.slug.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_default();
        let completed: Vec<&Value> = rows
            .iter()
            .filter(|r| {
                r.get("state").and_then(Value::as_str) == Some("COMPLETE")
                    && r.get("market_id")
                        .and_then(Value::as_str)
                        .is_some_and(|mid| mid.eq_ignore_ascii_case(&m))
            })
            .collect();
        let question = rows
            .iter()
            .find(|r| {
                r.get("market_id")
                    .and_then(Value::as_str)
                    .is_some_and(|mid| mid.eq_ignore_ascii_case(&m))
            })
            .and_then(|r| json_str(r, "question"))
            .unwrap_or_else(|| "Prediction Market".to_string());
        let resolved = market_info.map(|i| i.resolved).unwrap_or_else(|| {
            cached_mkt
                .as_ref()
                .and_then(|c| c.get("resolved").and_then(Value::as_bool))
                .unwrap_or(false)
        });
        let outcome = market_info.map(|i| i.outcome);
        let deadline = market_info
            .map(|i| i.deadline)
            .filter(|&d| d > 0)
            .or_else(|| {
                cached_mkt
                    .as_ref()
                    .and_then(|c| c.get("deadline"))
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                    })
            })
            .unwrap_or(0);
        let is_expired = !resolved && deadline > 0 && deadline <= now_sec;

        let yes_cost: f64 = completed
            .iter()
            .filter(|r| r.get("side").and_then(Value::as_str) == Some("YES"))
            .filter_map(|r| json_f64(r, "usdc_amount"))
            .sum();
        let no_cost: f64 = completed
            .iter()
            .filter(|r| r.get("side").and_then(Value::as_str) == Some("NO"))
            .filter_map(|r| json_f64(r, "usdc_amount"))
            .sum();

        let mut market_holders = Vec::new();
        let mut total_yes = 0.0_f64;
        let mut total_no = 0.0_f64;

        for (owner, addr) in &scan_addrs {
            let Some(pos) = pos_map.get(&(m_low.clone(), addr.to_lowercase())) else {
                continue;
            };
            if pos.claimed {
                continue;
            }
            let ys = (pos.yes_shares as f64) / 1e6;
            let ns = (pos.no_shares as f64) / 1e6;
            if ys > 0.0001 || ns > 0.0001 {
                total_yes += if ys > 0.0001 { ys } else { 0.0 };
                total_no += if ns > 0.0001 { ns } else { 0.0 };
                market_holders.push((*owner, addr.clone(), ys, ns));
            }
        }

        let yes_entry = if yes_cost > 0.0 && total_yes > 0.0001 {
            (yes_cost / total_yes).clamp(0.01, 0.99)
        } else {
            completed
                .iter()
                .find(|r| r.get("side").and_then(Value::as_str) == Some("YES"))
                .and_then(|r| json_f64(r, "entry_price"))
                .filter(|p| *p > 0.0 && *p < 1.0)
                .unwrap_or(0.5)
        };
        let no_entry = if no_cost > 0.0 && total_no > 0.0001 {
            (no_cost / total_no).clamp(0.01, 0.99)
        } else {
            completed
                .iter()
                .find(|r| r.get("side").and_then(Value::as_str) == Some("NO"))
                .and_then(|r| json_f64(r, "entry_price"))
                .filter(|p| *p > 0.0 && *p < 1.0)
                .unwrap_or(0.5)
        };

        for (owner, addr, ys, ns) in market_holders {
            let owner_suffix = if owner == "agent" { "-AGENT" } else { "" };
            if ys > 0.0001 {
                let first_yes = completed
                    .iter()
                    .find(|r| r.get("side").and_then(Value::as_str) == Some("YES"));
                positions.push(json!({
                    "id": format!("{uid}-{m}-YES{owner_suffix}"),
                    "side": "YES",
                    "owner": owner,
                    "holderAddress": addr,
                    "usdcAmount": ys * yes_entry,
                    "entryPrice": yes_entry,
                    "shares": ys,
                    "question": question,
                    "slug": slug,
                    "marketId": m,
                    "contractAddress": m,
                    "deadline": deadline,
                    "isExpired": is_expired,
                    "sellable": !resolved && !is_expired,
                    "state": "COMPLETE",
                    "claimed": false,
                    "resolved": resolved,
                    "outcome": outcome,
                    "isEstimate": false,
                    "txHash": first_yes.and_then(|r| json_str(r, "tx_hash")),
                    "timestamp": first_yes.and_then(|r| r.get("created_at").cloned()),
                }));
            }
            if ns > 0.0001 {
                let first_no = completed
                    .iter()
                    .find(|r| r.get("side").and_then(Value::as_str) == Some("NO"));
                positions.push(json!({
                    "id": format!("{uid}-{m}-NO{owner_suffix}"),
                    "side": "NO",
                    "owner": owner,
                    "holderAddress": addr,
                    "usdcAmount": ns * no_entry,
                    "entryPrice": no_entry,
                    "shares": ns,
                    "question": question,
                    "slug": slug,
                    "marketId": m,
                    "contractAddress": m,
                    "deadline": deadline,
                    "isExpired": is_expired,
                    "sellable": !resolved && !is_expired,
                    "state": "COMPLETE",
                    "claimed": false,
                    "resolved": resolved,
                    "outcome": outcome,
                    "isEstimate": false,
                    "txHash": first_no.and_then(|r| json_str(r, "tx_hash")),
                    "timestamp": first_no.and_then(|r| r.get("created_at").cloned()),
                }));
            }
        }
    }

    // Include recent in-flight pending trades from the last 24h so newly placed buys/sells show immediately
    let cutoff_ms = epoch_ms() - 86_400_000;
    for r in &rows {
        let st_str = r
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("INITIATED")
            .to_ascii_uppercase();
        if matches!(
            st_str.as_str(),
            "COMPLETE" | "FAILED" | "CANCELLED" | "DENIED"
        ) {
            continue;
        }
        let created_ok = r
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .is_none_or(|dt| dt.timestamp_millis() >= cutoff_ms);
        if !created_ok {
            continue;
        }
        let amt = json_f64(r, "usdc_amount").unwrap_or(0.0);
        let ep = json_f64(r, "entry_price").unwrap_or(0.5).max(0.01);
        let mid = json_str(r, "market_id").unwrap_or_default();
        let owner = if json_str(r, "user_id").is_some_and(|u| u.starts_with("agent_")) {
            "agent"
        } else {
            "user"
        };
        positions.push(json!({
            "id": json_str(r, "id").unwrap_or_default(),
            "side": json_str(r, "side").unwrap_or_else(|| "YES".into()),
            "owner": owner,
            "usdcAmount": amt.abs(),
            "entryPrice": ep,
            "shares": amt.abs() / ep,
            "question": json_str(r, "question").unwrap_or_else(|| "Prediction Market".into()),
            "marketId": mid,
            "contractAddress": mid,
            "state": st_str,
            "txHash": json_str(r, "tx_hash"),
            "timestamp": r.get("created_at").cloned(),
            "claimed": false,
            "resolved": false,
            "sellable": false,
        }));
    }

    let total_spent: f64 = positions
        .iter()
        .filter(|p| p.get("state").and_then(Value::as_str) == Some("COMPLETE"))
        .filter_map(|p| p.get("usdcAmount").and_then(Value::as_f64))
        .sum();
    let payload = json!({ "positions": positions, "totalSpent": format!("{total_spent:.2}") });
    state.portfolio_cache.set(uid, payload.clone()).await;
    json_response(StatusCode::OK, &payload)
}

async fn stats_get(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:/api/stats", 15, 300, move || async move {
            compute_stats(&st).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_stats(state: &AppState) -> Value {

    let take_bps: i64 = std::env::var("PLATFORM_TAKE_RATE_BPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);

    let mut markets_deployed = state.puls_cache.all_markets().len() as i64;
    let mut markets_resolved = 0_i64;
    let mut users = 0_i64;
    let mut trade_count = 0_i64;
    let mut volume_usdc = 0.0_f64;
    let mut agent_trades = 0_i64;
    let mut agent_volume = 0.0_f64;
    let mut seed_trades = 0_i64;
    let mut seed_volume = 0.0_f64;
    let mut agent_count = 0_i64;
    let mut nano_count = 0_i64;
    let mut nano_vol = 0.0_f64;

    if let Some(pool) = state.pg.as_ref() {
        if let Ok(Some(rpc_val)) =
            sqlx::query_scalar::<_, Value>("SELECT to_jsonb(t) FROM get_protocol_stats() t")
                .fetch_optional(pool)
                .await
        {
            markets_deployed = rpc_val
                .get("markets")
                .and_then(Value::as_i64)
                .unwrap_or(markets_deployed);
            markets_resolved = rpc_val
                .get("markets_resolved")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            users = rpc_val.get("users").and_then(Value::as_i64).unwrap_or(0);
            trade_count = rpc_val
                .get("trade_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            volume_usdc = rpc_val
                .get("volume_usdc")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            agent_trades = rpc_val
                .get("agent_trades")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            agent_volume = rpc_val
                .get("agent_volume")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            seed_trades = rpc_val
                .get("seed_trades")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            seed_volume = rpc_val
                .get("seed_volume")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            agent_count = rpc_val
                .get("agent_count")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            nano_count = rpc_val
                .get("nanopayments")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            nano_vol = rpc_val
                .get("nano_volume")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
        } else {
            markets_deployed =
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM deployed_markets")
                    .fetch_one(pool)
                    .await
                    .unwrap_or(markets_deployed);
            markets_resolved = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM deployed_markets WHERE resolved = true",
            )
            .fetch_one(pool)
            .await
            .unwrap_or(0);
            nano_count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM x402_payments")
                .fetch_one(pool)
                .await
                .unwrap_or(0);
            trade_count = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM trades WHERE state = 'COMPLETE'",
            )
            .fetch_one(pool)
            .await
            .unwrap_or(0);
        }
    }

    let r2 = |v: f64| (v * 100.0).round() / 100.0;
    json!({
        "trades": (trade_count - seed_trades).max(0),
        "volumeUsdc": v8_num(r2(volume_usdc - seed_volume)),
        "totalTradesOnChain": trade_count,
        "totalVolumeUsdc": v8_num(r2(volume_usdc)),
        "marketsDeployed": markets_deployed,
        "marketsResolved": markets_resolved,
        "users": users,
        "humanTrades": (trade_count - agent_trades - seed_trades).max(0),
        "agentTrades": agent_trades,
        "agents": agent_count,
        "humanVolumeUsdc": v8_num(r2(volume_usdc - agent_volume - seed_volume)),
        "agentVolumeUsdc": v8_num(r2(agent_volume)),
        "nanopayments": { "count": nano_count, "volumeUsdc": v8_num((nano_vol * 1e6).round() / 1e6) },
        "protocolRevenueUsdc": 0,
        "takeRateBps": take_bps,
        "updatedAt": chrono::Utc::now().to_rfc3339(),
    })
}

async fn live_get(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:/api/live", 10, 300, move || async move {
            compute_live(&st).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_live(state: &AppState) -> Value {
    let mut trades = 0_i64;
    let mut users = 0_i64;
    let mut markets = state.puls_cache.all_markets().len() as i64;
    let mut nanopayments = 0_i64;
    let mut last: Value = Value::Null;

    if let Some(pool) = state.pg.as_ref() {
        let (t, u, m, n, latest) = tokio::join!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM trades WHERE state = 'COMPLETE'")
                .fetch_one(pool),
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM wallets").fetch_one(pool),
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM deployed_markets").fetch_one(pool),
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM x402_payments").fetch_one(pool),
            sqlx::query_as::<_, (String, f64, String, String, chrono::DateTime<chrono::Utc>)>(
                "SELECT side, usdc_amount::float8, user_id, question, created_at FROM trades WHERE state = 'COMPLETE' ORDER BY created_at DESC LIMIT 1"
            )
            .fetch_optional(pool),
        );
        trades = t.unwrap_or(0);
        users = u.unwrap_or(0);
        markets = m.unwrap_or(markets);
        nanopayments = n.unwrap_or(0);
        if let Ok(Some((side, amt, uid, q, at))) = latest {
            let is_agent = uid == "house_pulse" || uid.starts_with("agent_");
            last = json!({
                "side": side.to_uppercase(),
                "amountUsdc": v8_num((amt * 100.0).round() / 100.0),
                "isAgent": is_agent,
                "question": q.replace("Agent:", "").trim().chars().take(80).collect::<String>(),
                "at": at.to_rfc3339(),
            });
        }
    }

    json!({
        "trades": trades,
        "users": users,
        "markets": markets,
        "nanopayments": nanopayments,
        "last": last,
        "ts": epoch_ms(),
    })
}

async fn economy_feed(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<EconomyQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(30).clamp(1, 100) as i64;
    let ck = format!("v1:economy:feed:{limit}");
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire(&ck, 15, 300, move || async move {
            compute_economy_feed(&st, limit).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_economy_feed(state: &AppState, limit: i64) -> Value {
    let mut feed = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT id::text, endpoint, payer, pay_to, amount_usdc::float8 AS amount_usdc, gateway_tx, raw, created_at \
             FROM x402_payments ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
    {
        for r in rows {
            let j = crate::db::pg_row_to_json(&r);
            let raw = j.get("raw").cloned().unwrap_or_else(|| json!({}));
            let from_raw = raw.get("agent").and_then(Value::as_str).or_else(|| j.get("payer").and_then(Value::as_str)).unwrap_or("");
            let to_raw = raw.get("counterparty").and_then(Value::as_str).or_else(|| j.get("pay_to").and_then(Value::as_str)).unwrap_or("");
            let gw = j.get("gateway_tx").and_then(Value::as_str).unwrap_or("");
            let tx = if gw.starts_with("0x") { Some(gw.to_string()) } else { None };
            let ep = j.get("endpoint").and_then(Value::as_str).unwrap_or("");
            let action = if ep == "signal_unlock" {
                "Signal unlocked"
            } else if ep == "agent_to_agent" {
                "x402 agent transfer"
            } else {
                "x402 nanopayment"
            };
            feed.push(json!({
                "id": j.get("id").cloned().unwrap_or(Value::Null),
                "txHash": tx,
                "arcscanUrl": tx.as_ref().map(|h| format!("https://testnet.arcscan.app/tx/{h}")),
                "from": j.get("payer").cloned().unwrap_or(Value::Null),
                "fromLabel": resolve_agent_display_name(from_raw),
                "fromRole": "agent",
                "to": j.get("pay_to").cloned().unwrap_or(Value::Null),
                "toLabel": resolve_agent_display_name(to_raw),
                "toRole": "agent",
                "amountUsdc": j.get("amount_usdc").and_then(Value::as_f64).unwrap_or(0.0),
                "action": action,
                "timestamp": j.get("created_at").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    let count = feed.len();
    json!({ "feed": feed, "totalCount": count, "source": "x402_payments" })
}

const LEADERBOARD_MASTER_KEY: &str = "lb:v3:master_all";

async fn leaderboard_get(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<LeaderboardQuery>,
) -> Response {
    let sort = q.sort.unwrap_or_else(|| "volume".to_string());
    let kind = q.kind.unwrap_or_else(|| "all".to_string());
    let limit = q.limit.unwrap_or(50).clamp(1, 500) as usize;
    let ck = format!("lb:v3:{sort}:{kind}:{limit}");
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire_if(
            &ck,
            30,
            600,
            |v| v.as_array().is_some_and(|a| !a.is_empty()),
            move || async move {
                let st_m = Arc::clone(&st);
                let master = st
                    .valkey
                    .get_or_swr_if(
                        LEADERBOARD_MASTER_KEY,
                        45,
                        600,
                        |v| v.as_array().is_some_and(|a| !a.is_empty()),
                        move || async move { compute_leaderboard_master(&st_m).await },
                    )
                    .await;
                slice_leaderboard(&master, &sort, &kind, limit)
            },
        )
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

fn slice_leaderboard(master: &Value, sort: &str, kind: &str, limit: usize) -> Value {
    let Some(items) = master.as_array() else {
        return Value::Array(Vec::new());
    };
    let mut out: Vec<Value> = items
        .iter()
        .filter(|row| {
            let is_agent = row.get("isAgent").and_then(Value::as_bool).unwrap_or(false);
            !((kind == "humans" && is_agent) || (kind == "agents" && !is_agent))
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        if sort == "pnl" {
            let pa = a.get("pnl").and_then(Value::as_f64).unwrap_or(0.0);
            let pb = b.get("pnl").and_then(Value::as_f64).unwrap_or(0.0);
            pb.total_cmp(&pa)
        } else {
            let va = a.get("volume").and_then(Value::as_f64).unwrap_or(0.0);
            let vb = b.get("volume").and_then(Value::as_f64).unwrap_or(0.0);
            vb.total_cmp(&va)
        }
    });
    out.truncate(limit);
    Value::Array(out)
}

pub(crate) async fn compute_leaderboard_master(state: &AppState) -> Value {
    let mut resolved_outcome: HashMap<String, bool> = HashMap::new();
    for m in state.puls_cache.all_markets() {
        if m.get("resolved").and_then(Value::as_bool) == Some(true)
            && let Some(out_bool) = m.get("outcome").and_then(Value::as_bool)
        {
            for key_field in [
                "contract_address",
                "contractAddress",
                "slug",
                "id",
                "conditionId",
            ] {
                if let Some(val) = m.get(key_field).and_then(Value::as_str) {
                    resolved_outcome.insert(val.to_ascii_lowercase(), out_bool);
                }
            }
        }
    }

    #[derive(Default)]
    struct TraderAgg {
        trades_count: i64,
        volume: f64,
        resolved_count: i64,
        wins_count: i64,
        pnl: f64,
    }

    type ProfileRow = (Option<String>, Option<String>, Option<String>);
    let mut agg: HashMap<String, TraderAgg> = HashMap::new();
    let mut profiles: HashMap<String, ProfileRow> = HashMap::new();

    if let Some(pool) = state.pg.as_ref() {
        // Execute all 3 Postgres queries concurrently instead of sequentially.
        let (drows_res, trows_res, prows_res) = tokio::join!(
            sqlx::query_as::<_, (String, bool)>(
                "SELECT LOWER(contract_address), outcome FROM deployed_markets \
                 WHERE resolved = TRUE AND outcome IS NOT NULL",
            )
            .fetch_all(pool),
            async {
                let mut tx = crate::db::begin_aggregate_read(pool).await?;
                let rows = sqlx::query_as::<_, (String, Option<String>, Option<String>, i64, f64, f64)>(
                    "SELECT user_id, LOWER(COALESCE(market_id, '')), UPPER(COALESCE(side, '')), \
                     COUNT(*)::bigint, SUM(ABS(COALESCE(usdc_amount, 0)))::float8, \
                     SUM(COALESCE(usdc_amount, 0))::float8 \
                     FROM trades WHERE state = 'COMPLETE' \
                     GROUP BY user_id, LOWER(COALESCE(market_id, '')), UPPER(COALESCE(side, ''))",
                )
                .fetch_all(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok::<_, sqlx::Error>(rows)
            },
            sqlx::query_as::<_, (String, Option<String>, Option<String>, Option<String>)>(
                "SELECT user_id, display_name, avatar_url, bio FROM profiles",
            )
            .fetch_all(pool),
        );

        if let Ok(drows) = drows_res {
            for (ca, out_bool) in drows {
                resolved_outcome.entry(ca).or_insert(out_bool);
            }
        }
        if let Ok(rows) = trows_res {
            for (uid, market_key, side, cnt, abs_vol, signed_vol) in rows {
                let entry = agg.entry(uid).or_default();
                entry.trades_count += cnt;
                entry.volume += abs_vol;

                let market_id_opt = market_key.as_deref().unwrap_or("");
                let side_str = side.as_deref().unwrap_or("");
                if side_str == "CLAIM" || signed_vol < 0.0 {
                    entry.pnl += abs_vol;
                } else if signed_vol > 0.0
                    && (side_str == "YES" || side_str == "NO")
                    && let Some(&outcome_yes) = resolved_outcome.get(market_id_opt)
                {
                    entry.resolved_count += cnt;
                    let won =
                        (outcome_yes && side_str == "YES") || (!outcome_yes && side_str == "NO");
                    if won {
                        entry.wins_count += cnt;
                        entry.pnl += abs_vol * 0.45;
                    } else {
                        entry.pnl -= abs_vol;
                    }
                }
            }
        }
        if let Ok(prows) = prows_res {
            for (uid, dn, av, bio) in prows {
                profiles.insert(uid, (dn, av, bio));
            }
        }
    }

    let out: Vec<Value> = agg
        .into_iter()
        .map(|(uid, st)| {
            let is_agent = uid == "house_pulse" || uid.starts_with("agent_");
            let prof = profiles.get(&uid);
            let display = prof
                .and_then(|p| p.0.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if is_agent {
                        resolve_agent_display_name(&uid)
                    } else {
                        "Puls Trader".to_string()
                    }
                });
            let avatar = prof
                .and_then(|p| p.1.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    format!("https://api.dicebear.com/7.x/bottts/png?size=128&seed={uid}")
                });
            let bio = prof.and_then(|p| p.2.clone()).unwrap_or_default();
            let win_rate = if st.resolved_count > 0 {
                ((st.wins_count as f64 / st.resolved_count as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            json!({
                "userId": uid,
                "isAgent": is_agent,
                "erc8004Id": null,
                "volume": (st.volume * 100.0).round() / 100.0,
                "pnl": (st.pnl * 100.0).round() / 100.0,
                "tradesCount": st.trades_count,
                "winRate": win_rate,
                "resolvedCount": st.resolved_count,
                "winsCount": st.wins_count,
                "displayName": display,
                "avatarUrl": avatar,
                "bio": bio,
            })
        })
        .collect();

    Value::Array(out)
}

async fn profile_get(
    Extension(state): Extension<Arc<AppState>>,
    Path(user_id): Path<String>,
) -> Response {
    let is_agent = user_id.starts_with("agent_");
    let owner_uid = user_id.trim_start_matches("agent_").to_string();
    let agent_uid = if is_agent {
        user_id.clone()
    } else {
        format!("agent_{user_id}")
    };

    let mut profile: Option<Value> = None;
    let mut trades: Vec<Value> = Vec::new();
    if let Some(pool) = state.pg.as_ref() {
        if let Ok(Some(row)) =
            sqlx::query("SELECT * FROM profiles WHERE user_id IN ($1, $2) LIMIT 1")
                .bind(&user_id)
                .bind(&owner_uid)
                .fetch_optional(pool)
                .await
        {
            profile = Some(crate::db::pg_row_to_json(&row));
        }

        if let Ok(rows) = sqlx::query(
            "SELECT * FROM trades WHERE user_id IN ($1, $2, $3) AND state = 'COMPLETE' ORDER BY created_at DESC LIMIT 100",
        )
        .bind(&user_id)
        .bind(&owner_uid)
        .bind(&agent_uid)
        .fetch_all(pool)
        .await
        {
            trades = rows.iter().map(crate::db::pg_row_to_json).collect();
        }
    }

    let profile_out = profile.unwrap_or_else(|| {
        let name = if is_agent {
            "AI Trading Agent".to_string()
        } else if let Some(addr) = user_id.strip_prefix("eth_") {
            format!("{}...{}", &addr[..6.min(addr.len())], &addr[addr.len().saturating_sub(4)..])
        } else {
            "Puls Trader".to_string()
        };
        json!({
            "user_id": user_id,
            "display_name": name,
            "avatar_url": format!("https://api.dicebear.com/7.x/bottts/png?size=128&seed={user_id}"),
            "bio": if is_agent { "Automated AI trading agent on PulsMarket." } else { "Active trader on PulsMarket." },
        })
    });

    let vol: f64 = trades
        .iter()
        .filter_map(|t| json_f64(t, "usdc_amount"))
        .map(f64::abs)
        .sum();
    let tcount = trades.len();

    json_response(
        StatusCode::OK,
        &json!({
            "profile": profile_out,
            "stats": {
                "volume": v8_num((vol * 100.0).round() / 100.0),
                "pnl": 0,
                "tradesCount": tcount,
                "winRate": 0,
            },
            "trades": trades,
        }),
    )
}

async fn profile_update(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = json_str(&body, "userId");
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        body_uid.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::OK,
            &json!({ "ok": true, "warning": "Profile saved locally only — database not configured." }),
        );
    };

    let display = json_str(&body, "displayName");
    let bio = json_str(&body, "bio");
    let avatar = json_str(&body, "avatarUrl");
    match sqlx::query(
        "INSERT INTO profiles (user_id, display_name, bio, avatar_url, updated_at) \
         VALUES ($1, $2, $3, $4, NOW()) \
         ON CONFLICT (user_id) DO UPDATE SET display_name = COALESCE(EXCLUDED.display_name, profiles.display_name), \
         bio = COALESCE(EXCLUDED.bio, profiles.bio), avatar_url = COALESCE(EXCLUDED.avatar_url, profiles.avatar_url), updated_at = NOW()",
    )
    .bind(&user.user_id)
    .bind(display)
    .bind(bio)
    .bind(avatar)
    .execute(pool)
    .await
    {
        Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(e) => {
            warn!("[profile/update] db error: {e}");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": e.to_string() }),
            )
        }
    }
}

async fn webhook_circle(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let enforce = std::env::var("CIRCLE_WEBHOOK_ENFORCE")
        .unwrap_or_else(|_| "true".to_string())
        .trim()
        .eq_ignore_ascii_case("true");
    match circle::verify_webhook_signature(&state, &headers, &raw_body).await {
        Some(false) => {
            return json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "Invalid signature" }),
            );
        }
        None if enforce => {
            return json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "Unverified webhook" }),
            );
        }
        _ => {}
    }

    let Ok(payload) = serde_json::from_slice::<Value>(&raw_body) else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "Invalid JSON" }));
    };

    if let Some(notif_id) =
        json_str(&payload, "notificationId").or_else(|| json_str(&payload, "id"))
    {
        let mut seen = state
            .processed_notifications
            .lock()
            .expect("notif mutex poisoned");
        if seen.contains(&notif_id) {
            return json_response(StatusCode::OK, &json!({ "ok": true }));
        }
        seen.push_back(notif_id);
        while seen.len() > 5000 {
            seen.pop_front();
        }
    }

    if json_str(&payload, "notificationType").as_deref() == Some("transactions.outbound")
        && let Some(tx) = payload.get("transaction")
        && let Some(tx_id) = json_str(tx, "id")
    {
        let st = json_str(tx, "state").unwrap_or_else(|| "COMPLETE".to_string());
        let tx_hash = json_str(tx, "txHash");
        if let Some(pool) = state.pg.as_ref() {
            let _ = sqlx::query(
                "UPDATE trades SET state = $1, tx_hash = COALESCE($2, tx_hash) WHERE tx_id = $3",
            )
            .bind(&st)
            .bind(tx_hash.as_deref())
            .bind(&tx_id)
            .execute(pool)
            .await;
        }
        info!("[webhook/circle] tx {tx_id} -> {st}");
    }

    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn webhook_quicknode(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<QuickNodeQuery>,
    Json(body): Json<Value>,
) -> Response {
    if let Ok(secret) = std::env::var("QUICKNODE_WEBHOOK_SECRET")
        && !secret.trim().is_empty()
    {
        let hdr = headers
            .get("x-qn-secret")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let qry = q.secret.as_deref().unwrap_or("");
        if hdr != secret && qry != secret {
            return json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "Unauthorized" }),
            );
        }
    }
    let count = match &body {
        Value::Array(arr) => arr.len(),
        Value::Object(_) => 1,
        _ => 0,
    };
    let _ = &state;
    json_response(StatusCode::OK, &json!({ "ok": true, "processed": count }))
}

type ImageCacheMap = HashMap<String, (Instant, String, Bytes)>;

fn image_proxy_cache() -> &'static std::sync::Mutex<ImageCacheMap> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ImageCacheMap>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

async fn image_proxy(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<ImageProxyQuery>,
) -> Response {
    let Some(mut url) = q
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "URL required" }));
    };
    // Unwrap accidental double-proxy URLs (e.g. weserv.nl wrapping /api/image-proxy?url=...)
    if url.contains("images.weserv.nl")
        && let Some((_, inner)) = url.split_once("url=")
    {
        let raw_inner = inner.split('&').next().unwrap_or("");
        if let Ok(decoded) = url_decode_lossy(raw_inner)
            && decoded.starts_with("http")
        {
            url = decoded;
        }
    }
    if url.contains("/api/image-proxy?url=")
        && let Some((_, inner)) = url.split_once("url=")
    {
        let raw_inner = inner.split('&').next().unwrap_or("");
        if let Ok(decoded) = url_decode_lossy(raw_inner)
            && decoded.starts_with("http")
        {
            url = decoded;
        }
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "URL must start with http:// or https://" }),
        );
    }

    // Serve hot thumbnails from bounded L1 byte cache (<1ms vs 600ms upstream S3 fetch).
    if let Ok(g) = image_proxy_cache().lock()
        && let Some((ts, ct, bytes)) = g.get(&url)
        && ts.elapsed() < Duration::from_secs(1800)
    {
        let mut out = Response::new(axum::body::Body::from(bytes.clone()));
        *out.status_mut() = StatusCode::OK;
        if let Ok(hv) = HeaderValue::from_str(ct) {
            out.headers_mut().insert(header::CONTENT_TYPE, hv);
        }
        out.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        return out;
    }

    let Ok(resp) = state
        .http
        .get(&url)
        .header(
            crate::reqwest::header::USER_AGENT,
            "PulsMarketImageProxy/1.0 (https://pulsmarket.tech)",
        )
        .timeout(Duration::from_secs(10))
        .send()
        .await
    else {
        return json_response(
            StatusCode::BAD_GATEWAY,
            &json!({ "error": "Failed to proxy image" }),
        );
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !resp.status().is_success() {
        return Response::builder()
            .status(status)
            .body(axum::body::Body::from("Failed to fetch image"))
            .unwrap_or_default();
    }
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/png")
        .to_string();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !bytes.is_empty() && bytes.len() <= 512 * 1024
        && let Ok(mut g) = image_proxy_cache().lock()
    {
        if g.len() >= 256 {
            let now = Instant::now();
            g.retain(|_, (ts, _, _)| now.duration_since(*ts) < Duration::from_secs(1800));
            if g.len() >= 256
                && let Some(oldest) = g.iter().min_by_key(|(_, (ts, _, _))| *ts).map(|(k, _)| k.clone())
            {
                g.remove(&oldest);
            }
        }
        g.insert(url, (Instant::now(), ct.clone(), bytes.clone()));
    }
    let mut out = Response::new(axum::body::Body::from(bytes));
    *out.status_mut() = StatusCode::OK;
    if let Ok(hv) = HeaderValue::from_str(&ct) {
        out.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    out.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    out
}

fn url_decode_lossy(s: &str) -> Result<String, ()> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(val) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).to_string())
}

async fn og_market_svg(
    Extension(state): Extension<Arc<AppState>>,
    Path(slug): Path<String>,
) -> Response {
    let mut question = slug.replace('-', " ");
    let mut yes_pct = 50_u64;
    if let Ok(Some(m)) = arc::fetch_gamma_market_by_slug(&state, &slug).await {
        if let Some(q) = m.get("question").and_then(Value::as_str) {
            question = q.to_string();
        }
        if let Some(raw_p) = m.get("outcomePrices").and_then(Value::as_str)
            && let Ok(Value::Array(prices)) = serde_json::from_str::<Value>(raw_p)
            && let Some(y) = prices.first().and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| v.as_f64())
            })
        {
            yes_pct = (y * 100.0).round() as u64;
        }
    }
    let esc_q = question
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="630" viewBox="0 0 1200 630">
  <rect width="1200" height="630" fill="#0B0F17"/>
  <text x="64" y="100" fill="#00E676" font-family="sans-serif" font-size="32" font-weight="bold">PULS MARKET · ARC TESTNET</text>
  <text x="64" y="260" fill="#FFFFFF" font-family="sans-serif" font-size="42" font-weight="bold">{esc_q}</text>
  <text x="64" y="500" fill="#00E676" font-family="sans-serif" font-size="56" font-weight="bold">YES {yes_pct}%  /  NO {}%</text>
</svg>"##,
        100_u64.saturating_sub(yes_pct)
    );
    crate::express_helpers::text_response(
        StatusCode::OK,
        &svg,
        "image/svg+xml; charset=utf-8",
        Some("public, max-age=300"),
    )
}
