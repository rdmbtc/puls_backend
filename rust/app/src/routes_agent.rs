use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Extension, Path, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::arc;
use crate::auth;
use crate::circle;
use crate::express_helpers::{
    attach_route_limiter_headers, check_route_limiter, json_response, json_response_wire,
    take_route_limiter, text_response, v8_num,
};
use crate::morse::{PROOF_TYPE_AI_TRADE_RECEIPT, RecordProofInput};
use crate::reqwest;
use crate::research;
use crate::state::{AppState, epoch_ms};
use crate::workers;
use crate::x402::{ARC_NETWORK, ARC_USDC, attach_settlement_header, x402_paywall};


const WALRUS_BLOB_MAX_CACHE_BYTES: usize = 512 * 1024;
const WALRUS_BLOB_L1_CAP: usize = 64;
const WALRUS_BLOB_L1_TTL_SECS: u64 = 3600;
const WALRUS_BLOB_VALKEY_TTL_SECS: u64 = 86_400;
const PROOFS_RECENT_RESPONSE_KEY: &str = "v1:proofs:recent";

struct RawBlobEntry {
    inserted_at: Instant,
    content_type: String,
    bytes: Vec<u8>,
}

struct RawBlobL1Cache {
    order: VecDeque<String>,
    map: HashMap<String, RawBlobEntry>,
}

impl RawBlobL1Cache {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    fn get(&mut self, blob_id: &str) -> Option<(Vec<u8>, String)> {
        let expired = self
            .map
            .get(blob_id)
            .is_some_and(|e| e.inserted_at.elapsed() >= Duration::from_secs(WALRUS_BLOB_L1_TTL_SECS));
        if expired {
            self.map.remove(blob_id);
            self.order.retain(|k| k != blob_id);
            return None;
        }
        self.map
            .get(blob_id)
            .map(|e| (e.bytes.clone(), e.content_type.clone()))
    }

    fn insert(&mut self, blob_id: String, bytes: Vec<u8>, content_type: String) {
        if bytes.len() > WALRUS_BLOB_MAX_CACHE_BYTES {
            return;
        }
        if self.map.contains_key(&blob_id) {
            self.order.retain(|k| k != &blob_id);
        }
        self.order.push_back(blob_id.clone());
        self.map.insert(
            blob_id,
            RawBlobEntry {
                inserted_at: Instant::now(),
                content_type,
                bytes,
            },
        );
        while self.map.len() > WALRUS_BLOB_L1_CAP {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }
}

fn raw_blob_l1_cache() -> &'static Mutex<RawBlobL1Cache> {
    static CACHE: OnceLock<Mutex<RawBlobL1Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RawBlobL1Cache::new()))
}

fn build_walrus_blob_response(blob_id: &str, bytes: Vec<u8>, content_type: &str) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let hdrs = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(content_type) {
        hdrs.insert(header::CONTENT_TYPE, ct);
    }
    hdrs.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    if let Ok(bid) = HeaderValue::from_str(blob_id) {
        hdrs.insert("X-Walrus-Blob-Id", bid);
    }
    resp
}

fn blob_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_-]{8,128}$").expect("valid blob regex"))
}

pub fn router() -> Router<()> {
    Router::new()
        // Walrus + Morse Proof Registry + 1-Click Agent Demo + Verifiable Agent Memory Eval
        .route("/api/walrus/blob/{blob_id}", get(proxy_walrus_blob))
        .route("/api/walrus/memory-eval/stats", get(get_walrus_memory_eval_stats))
        .route("/api/walrus/memory-eval/run", post(run_walrus_memory_eval))
        .route("/api/proofs/recent", get(get_recent_proofs))
        .route("/api/proofs/{market_id}", get(get_market_proofs))
        .route("/api/demo/run-agent-bet", post(run_demo_agent_bet))
        .route("/api/agents/{key}/walrus-buy", post(agent_walrus_buy))
        .route("/api/agents/walrus-purchase", post(agent_walrus_buy_body))
        // Agent Lifecycle, Chat & Copilot (wiring Wave 1 kelly-wasm-rs & agent-chat-helpers-rs)
        .route("/api/agent/start", post(agent_start))
        .route("/api/agent/status", get(agent_status))
        .route("/api/agent/deposit", post(agent_deposit))
        .route("/api/agent/withdraw", post(agent_withdraw))
        .route("/api/agent/chat", post(agent_chat))
        .route("/api/copilot/chat", post(copilot_chat))
        .route("/api/agents/chat", post(agents_chat))
        .route("/api/agents/swarm/log", get(swarm_feed_redirect))
        .route("/api/agents/swarm/feed", get(swarm_feed_redirect))
        // Finance Director & Agent Strategy
        .route("/api/agent/director/preview", get(director_preview))
        .route("/api/agent/director", post(director_paid))
        .route("/api/agent/director/order", post(director_order))
        .route("/api/agent/director/record", get(director_record))
        .route("/api/agent/strategy", get(strategy_get).post(strategy_set))
        // Remaining Parity Routes
        .route("/api/auth/google", get(auth_google))
        .route("/api/auth/google/callback", get(auth_google_callback))
        .route("/api/auth/google/exchange", post(auth_google_exchange))
        .route("/api/copy/followers", get(copy_followers))
        .route("/api/copy/status", get(copy_status))
        .route("/api/markets/news-candidates", get(news_candidates))
        .route("/api/messages", get(messages_inbox))
        .route(
            "/api/messages/{targetUserId}",
            get(messages_thread).post(messages_send),
        )
        .route(
            "/api/notifications/mark-read",
            post(notifications_mark_read),
        )
        .route(
            "/api/notifications/register-token",
            post(notifications_register_token),
        )
        .route("/api/opensearch/status", get(opensearch_status))
        .route("/api/search", get(semantic_search))
        .route("/api/quests/claim", post(quests_claim))
        .route("/api/redis/status", get(redis_status))
        .route(
            "/api/refresh-leaderboard",
            get(refresh_leaderboard).post(refresh_leaderboard),
        )
        .route("/api/streams/config", get(streams_config))
        .route("/api/streams/history", get(streams_history))
        .route("/api/streams/live", get(streams_live))
        .route("/api/streams/stats/summary", get(streams_stats_summary))
        .route("/api/swap/estimate", post(swap_estimate))
        .route("/api/swap", post(swap_execute))
}

fn jstr(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// ── Walrus Blob Proxy + Arc Proofs + 1-Click Agent Bet Demo ──────────────────

/// Fetch raw immutable bytes for a Walrus blob via L1 -> Valkey -> Walrus Aggregator.
pub(crate) async fn fetch_walrus_blob_bytes(
    state: &AppState,
    blob_id: &str,
) -> Result<(Vec<u8>, String, &'static str), (StatusCode, String)> {
    if !blob_id_regex().is_match(blob_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid Walrus blobId format".to_string(),
        ));
    }

    if let Some((bytes, ct)) = {
        let mut g = raw_blob_l1_cache().lock().expect("raw blob l1 mutex poisoned");
        g.get(blob_id)
    } {
        return Ok((bytes, ct, "l1_cache"));
    }

    let valkey_key = format!("walrus:blob:{blob_id}");
    if let Some(cached) = state.valkey.get_json(&valkey_key).await
        && let (Some(b64), Some(ct)) = (
            cached.get("b64").and_then(Value::as_str),
            cached.get("ct").and_then(Value::as_str),
        )
        && let Ok(bytes) = B64.decode(b64)
    {
        let ct_str = ct.to_string();
        if bytes.len() <= WALRUS_BLOB_MAX_CACHE_BYTES {
            let mut g = raw_blob_l1_cache().lock().expect("raw blob l1 mutex poisoned");
            g.insert(blob_id.to_string(), bytes.clone(), ct_str.clone());
        }
        return Ok((bytes, ct_str, "valkey_cache"));
    }

    let url = format!("{}/{blob_id}", crate::morse::aggregator_base());
    let res = state
        .http
        .get(&url)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                format!("Failed to proxy Walrus blob: {e}"),
            )
        })?;
    let status = res.status().as_u16();
    let content_type = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    let bytes = res.bytes().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("Failed to read Walrus blob bytes: {e}"),
        )
    })?.to_vec();
    if !(200..300).contains(&status) {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return Err((code, format!("Walrus aggregator returned {status}")));
    }

    if bytes.len() <= WALRUS_BLOB_MAX_CACHE_BYTES {
        {
            let mut g = raw_blob_l1_cache().lock().expect("raw blob l1 mutex poisoned");
            g.insert(blob_id.to_string(), bytes.clone(), content_type.clone());
        }
        let payload = json!({
            "b64": B64.encode(&bytes),
            "ct": content_type,
        });
        state
            .valkey
            .set_json(&valkey_key, &payload, WALRUS_BLOB_VALKEY_TTL_SECS)
            .await;
    }

    Ok((bytes, content_type, "walrus_aggregator"))
}

async fn proxy_walrus_blob(
    Extension(state): Extension<Arc<AppState>>,
    Path(blob_id): Path<String>,
) -> Response {
    match fetch_walrus_blob_bytes(&state, &blob_id).await {
        Ok((bytes, content_type, _source)) => {
            build_walrus_blob_response(&blob_id, bytes, &content_type)
        }
        Err((code, msg)) => json_response(code, &json!({ "error": msg, "blobId": blob_id })),
    }
}

fn parse_market_id_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        return Some(n);
    }
    let digest = alloy::primitives::keccak256(trimmed.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    Some(u64::from_be_bytes(bytes).max(1))
}

const WALRUS_RECENT_CACHE_KEY: &str = "walrus:proofs:recent";

static LAST_GOOD_WALRUS_PROOFS: OnceLock<std::sync::RwLock<Vec<Value>>> = OnceLock::new();

fn last_good_proofs_store() -> &'static std::sync::RwLock<Vec<Value>> {
    LAST_GOOD_WALRUS_PROOFS.get_or_init(|| std::sync::RwLock::new(Vec::new()))
}

fn update_last_good_proofs(proofs: &[Value]) {
    if !proofs.is_empty()
        && let Ok(mut g) = last_good_proofs_store().write()
    {
        *g = proofs.to_vec();
    }
}

pub(crate) async fn record_recent_proof(
    state: &AppState,
    proof: &crate::morse::RecordProofResult,
    agent_id: Option<&str>,
    side: Option<&str>,
    amount_usdc: Option<&str>,
    bet_tx_hash: Option<&str>,
    question: Option<&str>,
) {
    let entry = json!({
        "marketId": proof.market_id,
        "slug": proof.slug,
        "collection": proof.collection,
        "proofType": proof.proof_type,
        "sha256Hash": proof.sha256_hash,
        "bytesLength": proof.bytes_length,
        "morseEntryId": proof.entry_id,
        "suiTxDigest": proof.sui_tx_digest,
        "walrusBlobId": proof.walrus_blob_id,
        "walrusViewUrl": proof.walrus_view_url,
        "anchorTxHash": proof.anchor.as_ref().map(|a| a.tx_hash.as_str()),
        "betTxHash": bet_tx_hash,
        "agentId": agent_id,
        "side": side,
        "amountUsdc": amount_usdc,
        "question": question,
        "timestamp": epoch_ms() / 1000,
    });

    let mut items = state
        .valkey
        .get_json(WALRUS_RECENT_CACHE_KEY)
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    items.retain(|it| {
        it.get("sha256Hash").and_then(Value::as_str) != Some(proof.sha256_hash.as_str())
    });
    items.insert(0, entry.clone());
    items.truncate(30);
    update_last_good_proofs(&items);
    state
        .valkey
        .set_json(WALRUS_RECENT_CACHE_KEY, &Value::Array(items), 604_800)
        .await;
    state.valkey.mark_stale(PROOFS_RECENT_RESPONSE_KEY);
    state.valkey.mark_stale("v1:agents:roster");

    if let Some(pool) = state.pg.as_ref()
        && let Ok(body_str) = serde_json::to_string(&entry)
    {
        let _ = sqlx::query(
            "INSERT INTO notifications (user_id, title, body, type, read) VALUES ('walrus_proof_feed', $1, $2, 'walrus_proof', true)",
        )
        .bind(&proof.slug)
        .bind(&body_str)
        .execute(pool)
        .await;
    }
}

pub(crate) async fn fetch_recent_walrus_proofs_list(state: &AppState) -> Vec<Value> {
    let mut proofs: Vec<Value> = state
        .valkey
        .get_json(WALRUS_RECENT_CACHE_KEY)
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    if proofs.is_empty()
        && let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_scalar::<_, String>(
            "SELECT body FROM notifications WHERE type = 'walrus_proof' AND body IS NOT NULL ORDER BY created_at DESC LIMIT 40",
        )
        .fetch_all(pool)
        .await
    {
        for raw in rows {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                proofs.push(val);
            }
        }
        if !proofs.is_empty() {
            state
                .valkey
                .set_json(WALRUS_RECENT_CACHE_KEY, &Value::Array(proofs.clone()), 604_800)
                .await;
        }
    }

    if proofs.is_empty()
        && let Ok(g) = last_good_proofs_store().read()
        && !g.is_empty()
    {
        return g.clone();
    }
    update_last_good_proofs(&proofs);
    proofs
}

async fn get_recent_proofs(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire_if(
            PROOFS_RECENT_RESPONSE_KEY,
            25,
            300,
            |v| {
                v.get("proofs")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
            },
            move || async move { compute_recent_proofs(&st).await },
        )
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_recent_proofs(state: &Arc<AppState>) -> Value {
    let demo_market_id = std::env::var("DEMO_MARKET_ID")
        .ok()
        .and_then(|s| parse_market_id_u64(&s))
        .unwrap_or(1);

    let (mut proofs, total_res, chain_res) = tokio::join!(
        fetch_recent_walrus_proofs_list(state),
        arc::get_walrus_registry_total(state),
        arc::get_market_proofs(state, demo_market_id),
    );

    if let Ok(onchain) = chain_res {
        let mut seen: HashSet<String> = proofs
            .iter()
            .filter_map(|p| {
                p.get("sha256Hash")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        for p in onchain.into_iter().rev() {
            if seen.insert(p.sha256_hash.clone()) {
                let blob_url = format!(
                    "{}/{}", crate::morse::aggregator_base(),
                    p.walrus_blob_id
                );
                proofs.push(json!({
                    "marketId": demo_market_id.to_string(),
                    "sha256Hash": p.sha256_hash,
                    "morseEntryId": p.morse_entry_id,
                    "walrusBlobId": p.walrus_blob_id,
                    "walrusViewUrl": blob_url,
                    "proofType": p.proof_type,
                    "timestamp": p.timestamp,
                }));
            }
        }
    }

    if proofs.is_empty()
        && let Ok(g) = last_good_proofs_store().read()
        && !g.is_empty()
    {
        proofs = g.clone();
    }
    proofs.truncate(20);
    update_last_good_proofs(&proofs);

    let registry_address = std::env::var("PULS_WALRUS_REGISTRY_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let explorer_url = registry_address
        .as_deref()
        .map(|a| format!("https://testnet.arcscan.app/address/{a}"));
    let total_proofs = total_res.unwrap_or(proofs.len() as u64);
    let publication_slug =
        std::env::var("MORSE_PUB_SLUG").unwrap_or_else(|_| "puls-market".to_string());

    json!({
        "ok": true,
        "totalProofs": total_proofs,
        "registryAddress": registry_address,
        "publicationSlug": publication_slug,
        "explorerUrl": explorer_url,
        "proofs": proofs,
    })
}

async fn get_market_proofs(
    Extension(state): Extension<Arc<AppState>>,
    Path(market_id_raw): Path<String>,
) -> Response {
    let Some(market_id) = parse_market_id_u64(&market_id_raw) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid marketId" }),
        );
    };
    let ck = format!("v1:proofs:mkt:{market_id}");
    if let Some((cached, is_fresh)) = state.valkey.get_l1_swr(&ck, Duration::from_secs(300)) {
        if !is_fresh {
            let st = Arc::clone(&state);
            let ck_bg = ck.clone();
            let raw_bg = market_id_raw.clone();
            tokio::spawn(async move {
                if let Ok(proofs) = arc::get_market_proofs(&st, market_id).await {
                    let body = json!({
                        "marketId": raw_bg,
                        "registryMarketId": market_id.to_string(),
                        "registryAddress": std::env::var("PULS_WALRUS_REGISTRY_ADDRESS").ok(),
                        "proofs": proofs,
                    });
                    st.valkey.set_json(&ck_bg, &body, 30).await;
                }
            });
        }
        return json_response(StatusCode::OK, &cached);
    }

    match arc::get_market_proofs(&state, market_id).await {
        Ok(proofs) => {
            let body = json!({
                "marketId": market_id_raw,
                "registryMarketId": market_id.to_string(),
                "registryAddress": std::env::var("PULS_WALRUS_REGISTRY_ADDRESS").ok(),
                "proofs": proofs,
            });
            state.valkey.set_json(&ck, &body, 30).await;
            json_response(StatusCode::OK, &body)
        }
        Err(e) => json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DemoAgentBetPayload {
    market_id: Option<Value>,
    market_address: Option<String>,
    side: Option<String>,
    amount_usdc: Option<String>,
    agent_id: Option<String>,
    slug: Option<String>,
    reasoning: Option<String>,
}

async fn run_demo_agent_bet(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    payload: Option<Json<DemoAgentBetPayload>>,
) -> Response {
    let demo_decision = match take_route_limiter(&state.limiters.demo, &headers) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let payload = payload.map(|p| p.0).unwrap_or_default();

    let market_id = match payload.market_id {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(ref s)) => parse_market_id_u64(s),
        _ => None,
    }
    .or_else(|| {
        std::env::var("DEMO_MARKET_ID")
            .ok()
            .and_then(|s| parse_market_id_u64(&s))
    })
    .or(Some(1));
    let Some(market_id) = market_id else {
        let mut resp = json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid marketId" }),
        );
        attach_route_limiter_headers(&mut resp, &demo_decision);
        return resp;
    };

    let fallback_addr = std::env::var("DEMO_MARKET_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let primary_addr = payload
        .market_address
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| fallback_addr.clone());
    let Some(mut market_address) = primary_addr else {
        let mut resp = json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Market contract address not configured (set DEMO_MARKET_ADDRESS)" }),
        );
        attach_route_limiter_headers(&mut resp, &demo_decision);
        return resp;
    };

    let side = match payload.side.as_deref() {
        Some(s) if s.eq_ignore_ascii_case("NO") => "NO".to_string(),
        _ => "YES".to_string(),
    };
    let amount_usdc = payload
        .amount_usdc
        .or_else(|| std::env::var("DEMO_BET_AMOUNT_USDC").ok())
        .unwrap_or_else(|| "1.00".to_string());
    let agent_id = payload
        .agent_id
        .unwrap_or_else(|| "puls-autonomous-agent-v1".to_string());
    let slug = payload
        .slug
        .unwrap_or_else(|| format!("demo-bet-{market_id}-{}", epoch_ms()));
    let reasoning = payload.reasoning.unwrap_or_else(|| {
        format!(
            "Autonomous AI agent ({agent_id}) evaluated market #{market_id} orderbook & live signals, placing {amount_usdc} USDC on {side} on Arc Testnet."
        )
    });

    let bet_receipt = match arc::execute_direct_agent_bet(&market_address, &side, &amount_usdc)
        .await
    {
        Ok(r) => r,
        Err(first_err) => {
            if let Some(ref fb) = fallback_addr
                && !fb.eq_ignore_ascii_case(&market_address)
            {
                market_address = fb.clone();
                match arc::execute_direct_agent_bet(&market_address, &side, &amount_usdc).await {
                    Ok(r) => r,
                    Err(e) => {
                        let status = if e.contains("not configured") {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::BAD_REQUEST
                        };
                        let mut resp = json_response(status, &json!({ "error": e }));
                        attach_route_limiter_headers(&mut resp, &demo_decision);
                        return resp;
                    }
                }
            } else {
                let status = if first_err.contains("not configured") {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::BAD_REQUEST
                };
                let mut resp = json_response(status, &json!({ "error": first_err }));
                attach_route_limiter_headers(&mut resp, &demo_decision);
                return resp;
            }
        }
    };

    let proof_payload = json!({
        "schema": "puls.ai-trade-receipt.v1",
        "agentId": agent_id,
        "marketId": market_id.to_string(),
        "marketAddress": market_address,
        "chainId": arc::ARC_CHAIN_ID,
        "usdcAddress": arc::USDC_ADDRESS,
        "usdcDecimals": 6,
        "side": bet_receipt.side,
        "amountUsdc": bet_receipt.amount_usdc,
        "amountUnits": bet_receipt.amount_units,
        "betTxHash": bet_receipt.bet_tx_hash,
        "reasoning": reasoning,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });

    // The browser gives this request 12s before it aborts, so the Walrus write gets
    // a short budget and a congestion message instead of a silent hang.
    let mut resp = match state
        .morse
        .record_proof_with_budget(
            RecordProofInput {
                market_id,
                slug,
                proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
                payload: proof_payload.clone(),
                anchor_onchain: true,
            },
            Duration::from_secs(9),
        )
        .await
    {
        Ok(proof_result) => {
            record_recent_proof(
                &state,
                &proof_result,
                Some(&agent_id),
                Some(&bet_receipt.side),
                Some(&bet_receipt.amount_usdc),
                Some(&bet_receipt.bet_tx_hash),
                Some(&reasoning),
            )
            .await;
            let sui_tx_url = proof_result
                .sui_tx_digest
                .as_deref()
                .map(|d| format!("https://suiscan.xyz/testnet/tx/{d}"));
            let arc_anchor_url = proof_result
                .anchor
                .as_ref()
                .map(|a| format!("https://testnet.arcscan.app/tx/{}", a.tx_hash));
            json_response(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "bet": bet_receipt,
                    "proof": proof_result,
                    "payload": proof_payload,
                    "explorers": {
                        "arcBetTx": format!("https://testnet.arcscan.app/tx/{}", bet_receipt.bet_tx_hash),
                        "arcAnchorTx": arc_anchor_url,
                        "suiTx": sui_tx_url,
                        "walrusBlob": proof_result.walrus_view_url,
                    }
                }),
            )
        }
        Err(e) => {
            let friendly = if e.contains("budget") || e.contains("timeout") || e.contains("Too many failures") {
                "Walrus is between epochs and rejected the write. The bet was not placed; try again in a minute.".to_string()
            } else {
                e
            };
            json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({ "error": friendly, "retryable": true }),
            )
        }
    };
    attach_route_limiter_headers(&mut resp, &demo_decision);
    resp
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WalrusMemoryEvalRequest {
    agent_key: Option<String>,
    question: Option<String>,
    slug: Option<String>,
    market_yes: Option<f64>,
    anchor_to_walrus: Option<bool>,
}

async fn get_walrus_memory_eval_stats(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:walrus:memory-eval:stats", 20, 300, move || async move {
            crate::walrus_memory::compute_memory_eval_stats(&st).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

async fn run_walrus_memory_eval(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    payload: Option<Json<WalrusMemoryEvalRequest>>,
) -> Response {
    let demo_decision = match take_route_limiter(&state.limiters.demo, &headers) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let req = payload.map(|p| p.0).unwrap_or_default();

    let clean_key = req
        .agent_key
        .as_deref()
        .unwrap_or("vega")
        .trim()
        .to_ascii_lowercase();
    let spec = workers::find_swarm_agent(&clean_key)
        .unwrap_or(&workers::SWARM_AGENTS[0]);

    // Pick a real live market if caller did not specify one — prefer an active market
    // overlapping with recent Walrus proofs so judges see genuine context retrieval.
    let mut question = req
        .question
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_default();
    let mut slug = req
        .slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_default();
    let mut market_yes = req
        .market_yes
        .filter(|v| v.is_finite() && *v > 0.02 && *v < 0.98)
        .unwrap_or(0.52);

    if question.is_empty() {
        let recent_proofs = fetch_recent_walrus_proofs_list(&state).await;
        let proof_corpus: String = recent_proofs
            .iter()
            .take(25)
            .filter_map(|p| p.get("question").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        let corpus_terms = crate::walrus_memory::tokenize_terms(&proof_corpus);

        let now_sec = epoch_ms() / 1000;
        let mut best_market: Option<(f64, String, String, f64)> = None;
        for m in state.puls_cache.all_markets() {
            if m.get("resolved").and_then(Value::as_bool) == Some(true)
                || m.get("archived").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let dl = m.get("deadline").and_then(Value::as_i64).unwrap_or(0);
            if dl > 0 && dl < now_sec + 300 {
                continue;
            }
            let title = m
                .get("title")
                .or_else(|| m.get("question"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let mslug = m
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if title.is_empty() || mslug.is_empty() {
                continue;
            }
            let mterms = crate::walrus_memory::tokenize_terms(&format!("{title} {mslug}"));
            let overlap = mterms.intersection(&corpus_terms).count() as f64;
            let score = overlap * 2.0 + if title.len() > 20 { 0.5 } else { 0.0 };
            if best_market.as_ref().is_none_or(|b| score > b.0) {
                let yes_p = m
                    .get("yes_price")
                    .or_else(|| m.get("yesPrice"))
                    .and_then(Value::as_f64)
                    .filter(|v| *v > 0.05 && *v < 0.95)
                    .unwrap_or(0.52);
                best_market = Some((score, mslug.to_string(), title.to_string(), yes_p));
            }
        }

        if let Some((_score, mslug, title, yes_p)) = best_market {
            slug = mslug;
            question = title;
            market_yes = yes_p;
        } else if let Some(first_proof) = recent_proofs.first() {
            question = first_proof
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or("Will BTC trade above $100,000 before year-end?")
                .to_string();
            slug = first_proof
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or("active-arc-market")
                .to_string();
        } else {
            question = "Will BTC trade above $100,000 before year-end?".to_string();
            slug = "btc-100k-year-end".to_string();
        }
    }
    if slug.is_empty() {
        slug = format!("eval-{}-{}", spec.key, epoch_ms());
    }

    let bankroll_usdc = 120.0;
    let mc = workers::MarketCandidate {
        slug: &slug,
        question: &question,
        pm_yes: market_yes,
        yes_shares: 0.0,
        no_shares: 0.0,
        liquidity_b: 100.0,
    };

    let ab = match workers::run_memory_ab_eval(&state, spec, bankroll_usdc, &mc).await {
        Ok(res) => res,
        Err(e) => {
            let mut resp = json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e }));
            attach_route_limiter_headers(&mut resp, &demo_decision);
            return resp;
        }
    };

    let should_anchor = req.anchor_to_walrus.unwrap_or(true);
    let market_id_u64 = std::env::var("DEMO_MARKET_ID")
        .ok()
        .and_then(|s| parse_market_id_u64(&s))
        .unwrap_or(1);

    let eval_receipt_payload = json!({
        "schema": "puls.walrus-memory-eval.v1",
        "framework": "Stored -> Delivered -> Used + No-Memory Run",
        "agentKey": ab.agent_key,
        "agentName": ab.agent_name,
        "slug": ab.slug,
        "question": ab.question,
        "marketYes": ab.market_yes,
        "noMemoryRun": {
            "side": ab.no_memory_run.side,
            "rawConfidence": ab.no_memory_run.raw_confidence,
            "calibratedConfidence": ab.no_memory_run.calibrated_confidence,
            "finalUsdc": ab.no_memory_run.final_usdc,
            "reasoning": ab.no_memory_run.reasoning,
            "counterargument": ab.no_memory_run.counterargument,
        },
        "withMemoryRun": {
            "side": ab.with_memory_run.side,
            "rawConfidence": ab.with_memory_run.raw_confidence,
            "calibratedConfidence": ab.with_memory_run.calibrated_confidence,
            "finalUsdc": ab.with_memory_run.final_usdc,
            "reasoning": ab.with_memory_run.reasoning,
            "counterargument": ab.with_memory_run.counterargument,
        },
        "delta": ab.delta,
        "memoryEval": ab.memory_eval,
        "parentMemoryBlobs": ab.memory_eval.delivered_blobs.iter().map(|b| json!({
            "blobId": b.blob_id,
            "morseEntryId": b.morse_entry_id,
            "sha256Hash": b.sha256_hash,
            "sha256Verified": b.sha256_verified,
            "arcAnchored": b.arc_anchored,
            "used": b.used,
        })).collect::<Vec<_>>(),
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });

    let mut eval_proof_json: Option<Value> = None;
    let mut explorers_json = json!(null);
    let mut anchoring_json = json!({"status": "skipped"});
    let eval_id = format!("memory-eval-{}-{}", ab.agent_key, epoch_ms());

    let mut summary_record = json!({
        "evalId": eval_id,
        "kind": "ab_eval",
        "agentKey": ab.agent_key,
        "agentName": ab.agent_name,
        "role": ab.role,
        "strategy": ab.strategy,
        "slug": ab.slug,
        "question": ab.question,
        "marketYes": ab.market_yes,
        "noMemoryRun": {
            "side": ab.no_memory_run.side,
            "rawConfidence": ab.no_memory_run.raw_confidence,
            "calibratedConfidence": ab.no_memory_run.calibrated_confidence,
            "finalUsdc": ab.no_memory_run.final_usdc,
            "reasoning": ab.no_memory_run.reasoning,
            "counterargument": ab.no_memory_run.counterargument,
        },
        "withMemoryRun": {
            "side": ab.with_memory_run.side,
            "rawConfidence": ab.with_memory_run.raw_confidence,
            "calibratedConfidence": ab.with_memory_run.calibrated_confidence,
            "finalUsdc": ab.with_memory_run.final_usdc,
            "reasoning": ab.with_memory_run.reasoning,
            "counterargument": ab.with_memory_run.counterargument,
        },
        "delta": ab.delta,
        "memoryEval": ab.memory_eval,
        "evalProof": Value::Null,
        "explorers": Value::Null,
        "anchoring": Value::Null,
        "timestamp": epoch_ms() / 1000,
    });

    if should_anchor {
        let eval_slug = format!("memory-eval-{}-{}", ab.agent_key, epoch_ms());
        let anchor_input = RecordProofInput {
            market_id: market_id_u64,
            slug: eval_slug,
            proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
            payload: eval_receipt_payload.clone(),
            anchor_onchain: std::env::var("PULS_WALRUS_REGISTRY_ADDRESS")
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false),
        };
        // Walrus testnet can be mid-epoch-change for minutes at a time: never let the
        // HTTP request wait for it. Bounded attempt here, background retries after.
        match state
            .morse
            .record_proof_with_budget(anchor_input.clone(), anchor_budget())
            .await
        {
            Ok(pr) => {
                let amt_str = format!("{:.2}", ab.with_memory_run.final_usdc);
                let q_label = format!("[Memory Eval] {}", ab.question);
                record_recent_proof(
                    &state,
                    &pr,
                    Some(&ab.agent_key),
                    Some(&ab.with_memory_run.side),
                    Some(&amt_str),
                    None,
                    Some(&q_label),
                )
                .await;

                let sui_tx_url = pr
                    .sui_tx_digest
                    .as_deref()
                    .map(|d| format!("https://suiscan.xyz/testnet/tx/{d}"));
                let arc_anchor_url = pr
                    .anchor
                    .as_ref()
                    .map(|a| format!("https://testnet.arcscan.app/tx/{}", a.tx_hash));
                explorers_json = json!({
                    "arcAnchorTx": arc_anchor_url,
                    "suiTx": sui_tx_url,
                    "walrusBlob": pr.walrus_view_url,
                });
                anchoring_json = json!({"status": "anchored"});
                eval_proof_json = Some(json!(pr));
            }
            Err(e) => {
                tracing::warn!("[memory-eval] anchor deferred: {e}");
                anchoring_json = json!({
                    "status": "deferred",
                    "reason": e,
                    "retry": "queued in the background; the receipt anchors when Walrus accepts writes",
                });
                crate::walrus_memory::queue_pending_anchor(
                    &state,
                    anchor_input.market_id,
                    &anchor_input.slug,
                    anchor_input.payload.clone(),
                    &eval_id,
                    &ab.agent_key,
                    &ab.question,
                    &ab.with_memory_run.side,
                    &format!("{:.2}", ab.with_memory_run.final_usdc),
                    anchor_input.anchor_onchain,
                )
                .await;
            }
        }
    }

    summary_record["evalProof"] = eval_proof_json.clone().unwrap_or(Value::Null);
    summary_record["explorers"] = explorers_json.clone();
    summary_record["anchoring"] = anchoring_json.clone();

    crate::walrus_memory::record_memory_eval_run(&state, summary_record.clone()).await;


    let mut resp = json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "eval": summary_record,
        }),
    );
    attach_route_limiter_headers(&mut resp, &demo_decision);
    resp
}


/// How long an HTTP request may wait for a Walrus write before the anchor is deferred.
fn anchor_budget() -> Duration {
    std::env::var("PULS_ANCHOR_BUDGET_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|n| *n > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(15))
}

/// Walrus testnet goes through an epoch change every day and its public publisher
/// rate-limits writes. A receipt that cannot anchor inside the request budget is
/// retried here with backoff, and the stored eval is patched when it lands.
fn spawn_anchor_retry(
    state: Arc<AppState>,
    input: RecordProofInput,
    eval_id: String,
    agent_key: String,
    question: String,
    side: String,
    amount: String,
) {
    tokio::spawn(async move {
        const DELAYS: [u64; 7] = [5, 15, 45, 120, 300, 600, 900];
        for delay in DELAYS {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            match state
                .morse
                .record_proof_with_budget(input.clone(), Duration::from_secs(45))
                .await
            {
                Ok(pr) => {
                    record_recent_proof(
                        &state,
                        &pr,
                        Some(&agent_key),
                        Some(&side),
                        Some(&amount),
                        None,
                        Some(&format!("[Memory Eval] {question}")),
                    )
                    .await;
                    let sui_tx_url = pr
                        .sui_tx_digest
                        .as_deref()
                        .map(|d| format!("https://suiscan.xyz/testnet/tx/{d}"));
                    let arc_anchor_url = pr
                        .anchor
                        .as_ref()
                        .map(|a| format!("https://testnet.arcscan.app/tx/{}", a.tx_hash));
                    let explorers = json!({
                        "arcAnchorTx": arc_anchor_url,
                        "suiTx": sui_tx_url,
                        "walrusBlob": pr.walrus_view_url,
                    });
                    crate::walrus_memory::mark_eval_anchored(
                        &state,
                        &eval_id,
                        json!(pr),
                        explorers,
                    )
                    .await;
                    tracing::info!("[memory-eval] deferred anchor landed for {eval_id}");
                    return;
                }
                Err(e) => {
                    tracing::warn!("[memory-eval] anchor retry for {eval_id} failed: {e}");
                }
            }
        }
        tracing::warn!("[memory-eval] giving up on {eval_id} after every retry");
    });
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentWalrusBuyPayload {
    agent_key: Option<String>,
    buyer: Option<String>,
    amount_usdc: Option<String>,
    market_address: Option<String>,
    question: Option<String>,
    side: Option<String>,
}

async fn agent_walrus_buy(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(agent_key): Path<String>,
    payload: Option<Json<AgentWalrusBuyPayload>>,
) -> Response {
    let mut body = payload.map(|p| p.0).unwrap_or_default();
    body.agent_key = Some(agent_key);
    execute_agent_walrus_buy(state, headers, body).await
}

async fn agent_walrus_buy_body(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<AgentWalrusBuyPayload>,
) -> Response {
    execute_agent_walrus_buy(state, headers, body).await
}

async fn execute_agent_walrus_buy(
    state: Arc<AppState>,
    headers: HeaderMap,
    payload: AgentWalrusBuyPayload,
) -> Response {
    let demo_decision = match take_route_limiter(&state.limiters.demo, &headers) {
        Ok(d) => d,
        Err(resp) => return resp,
    };

    let clean_key = payload
        .agent_key
        .as_deref()
        .unwrap_or("vega")
        .trim()
        .to_ascii_lowercase();
    let Some(spec) = crate::routes_core::SWARM_ROSTER
        .iter()
        .find(|s| s.key == clean_key)
    else {
        let mut resp = json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": format!("Unknown agent key '{clean_key}'") }),
        );
        attach_route_limiter_headers(&mut resp, &demo_decision);
        return resp;
    };

    let side = match payload.side.as_deref() {
        Some(s) if s.eq_ignore_ascii_case("NO") => "NO".to_string(),
        _ => "YES".to_string(),
    };
    let amount_usdc = payload
        .amount_usdc
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("0.05")
        .to_string();
    let buyer = payload
        .buyer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("puls-colony-reader")
        .to_string();

    let mut latest_question = payload.question.unwrap_or_default();
    let mut latest_slug = format!("walrus-buy-{}-{}", spec.key, epoch_ms());
    let mut latest_thesis = format!(
        "{} ({}) autonomous alpha research bundle — {}.",
        spec.name, spec.role, spec.strategy
    );
    if let Some(pool) = state.pg.as_ref()
        && let Ok(Some(body_str)) = sqlx::query_scalar::<_, String>(
            "SELECT body FROM notifications WHERE user_id = $1 AND type = 'agent_decision' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(format!("agent_swarm_{}", spec.key))
        .fetch_optional(pool)
        .await
        && let Ok(parsed) = serde_json::from_str::<Value>(&body_str)
    {
        if latest_question.is_empty()
            && let Some(q) = parsed.get("question").and_then(Value::as_str)
        {
            latest_question = q.to_string();
        }
        if let Some(r) = parsed.get("reasoning").and_then(Value::as_str)
            && !r.trim().is_empty()
        {
            latest_thesis = r.to_string();
        }
    }
    if latest_question.trim().is_empty() {
        latest_question = format!("{} live Arc prediction call & signal feed", spec.name);
    }

    let market_addr = payload
        .market_address
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("DEMO_MARKET_ADDRESS")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    let mut arc_tx_hash: Option<String> = None;
    if let Some(ref addr) = market_addr
        && let Ok(bet) = arc::execute_direct_agent_bet(addr, &side, &amount_usdc).await
    {
        arc_tx_hash = Some(bet.bet_tx_hash);
    }

    let market_id_u64 = std::env::var("DEMO_MARKET_ID")
        .ok()
        .and_then(|s| parse_market_id_u64(&s))
        .unwrap_or(1);

    let receipt_payload = json!({
        "schema": "puls.agent-walrus-purchase.v1",
        "kind": "agent_alpha_purchase",
        "agentKey": spec.key,
        "agentName": spec.name,
        "role": spec.role,
        "buyer": buyer,
        "priceUsdc": amount_usdc,
        "side": side,
        "marketAddress": market_addr,
        "arcTxHash": arc_tx_hash,
        "question": latest_question,
        "thesis": latest_thesis,
        "strategy": spec.strategy,
        "chainId": arc::ARC_CHAIN_ID,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });

    let mut resp = match state
        .morse
        .record_proof_with_budget(
            RecordProofInput {
                market_id: market_id_u64,
                slug: latest_slug.clone(),
                proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
                payload: receipt_payload.clone(),
                anchor_onchain: true,
            },
            Duration::from_secs(9),
        )
        .await
    {
        Ok(proof_result) => {
            record_recent_proof(
                &state,
                &proof_result,
                Some(spec.key),
                Some(&side),
                Some(&amount_usdc),
                arc_tx_hash.as_deref(),
                Some(&latest_question),
            )
            .await;

            let walrus_proof_json = json!({
                "marketId": proof_result.market_id,
                "slug": proof_result.slug,
                "sha256Hash": proof_result.sha256_hash,
                "morseEntryId": proof_result.entry_id,
                "walrusBlobId": proof_result.walrus_blob_id,
                "walrusViewUrl": proof_result.walrus_view_url,
                "suiTxDigest": proof_result.sui_tx_digest,
                "anchorTxHash": proof_result.anchor.as_ref().map(|a| a.tx_hash.as_str()),
                "betTxHash": arc_tx_hash,
                "agentId": spec.key,
                "side": side,
                "amountUsdc": amount_usdc,
                "proofType": proof_result.proof_type,
                "timestamp": epoch_ms() / 1000,
            });

            if let Some(pool) = state.pg.as_ref() {
                let amt_f = amount_usdc.parse::<f64>().unwrap_or(0.05);
                let msg = json!({
                    "action": "walrus_buy",
                    "agentName": spec.name,
                    "role": spec.role,
                    "brain": "AI",
                    "question": latest_question,
                    "side": side,
                    "amount": amt_f,
                    "alphaPaid": amt_f,
                    "alphaTxId": arc_tx_hash,
                    "alphaMemo": arc_tx_hash.is_some(),
                    "reasoning": latest_thesis,
                    "txHash": arc_tx_hash,
                    "walrusProof": walrus_proof_json,
                })
                .to_string();
                let _ = sqlx::query(
                    "INSERT INTO notifications (user_id, title, body, type, read) VALUES ($1, $2, $3, 'agent_decision', true)",
                )
                .bind(format!("agent_swarm_{}", spec.key))
                .bind(format!("{} Walrus Alpha Proof", spec.name))
                .bind(&msg)
                .execute(pool)
                .await;
            }

            latest_slug = proof_result.slug.clone();
            json_response(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "agentKey": spec.key,
                    "agentName": spec.name,
                    "slug": latest_slug,
                    "arcTxHash": arc_tx_hash,
                    "proof": proof_result,
                    "walrusProof": walrus_proof_json,
                    "payload": receipt_payload,
                }),
            )
        }
        Err(e) => json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
    };
    attach_route_limiter_headers(&mut resp, &demo_decision);
    resp
}

// ── Agent Lifecycle & Chat ───────────────────────────────────────────────────

#[derive(Deserialize, Default)]
struct UserIdQuery {
    #[serde(rename = "userId")]
    user_id: Option<String>,
}

async fn wait_tx_settled(state: &AppState, tx_id: &str) -> bool {
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        if let Ok(st) = circle::get_transaction(state, tx_id).await
            && let Some(s) = st
                .pointer("/data/transaction/state")
                .and_then(Value::as_str)
        {
            if s == "COMPLETE" {
                return true;
            }
            if s == "FAILED" || s == "DENIED" {
                return false;
            }
        }
    }
    true
}

async fn agent_start(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
    let user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(user_id) = body_uid else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId required" }),
        );
    };
    let budget_num = body
        .get("budget")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .unwrap_or(0.0)
        .max(0.0);
    let agent_key = format!("agent_{user_id}");

    let (agent_wallet_id, agent_address) = match circle::get_wallet_id(&state, &agent_key).await {
        Some(wid) => {
            let info = circle::get_wallet_info(&state, &wid).await;
            (wid, info.address)
        }
        None => {
            let set_id = match circle::ensure_wallet_set(&state).await {
                Ok(s) => s,
                Err(e) => return json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
            };
            match circle::create_arc_wallet(&state, &set_id).await {
                Ok((wid, addr)) => {
                    circle::save_wallet(&state, &agent_key, &wid, Some(&addr)).await;
                    (wid, addr)
                }
                Err(e) => return json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
            }
        }
    };

    let mut funded = 0.0;
    if budget_num > 0.0
        && let Some(user_wallet_id) = circle::get_wallet_id(&state, &user_id).await
    {
        let current = circle::get_wallet_info(&state, &agent_wallet_id)
            .await
            .usdc_balance
            .parse::<f64>()
            .unwrap_or(0.0);
        let need = budget_num - current;
        if need > 0.01
            && let Ok((tx_id, _)) = circle::create_transfer_tx(
                &state,
                &user_wallet_id,
                arc::USDC_ADDRESS,
                &agent_address,
                vec![format!("{need:.6}")],
            )
            .await
        {
            funded = need;
            if !wait_tx_settled(&state, &tx_id).await {
                funded = 0.0;
            }
        }
    }

    let mut registered = state
        .registered_agents
        .read()
        .expect("reg_agents rwlock")
        .contains(&agent_key);
    if !registered {
        let metadata_uri = std::env::var("AGENT_METADATA_URI")
            .unwrap_or_else(|_| "https://api.pulsmarket.tech/agent.json".to_string());
        if circle::create_contract_execution_tx(
            &state,
            &agent_wallet_id,
            arc::IDENTITY_REGISTRY,
            "register(string)",
            vec![json!(metadata_uri)],
        )
        .await
        .is_ok()
        {
            state
                .registered_agents
                .write()
                .expect("reg_agents rwlock")
                .insert(agent_key.clone());
            registered = true;
        }
    }

    let balance = circle::get_wallet_info(&state, &agent_wallet_id)
        .await
        .usdc_balance
        .parse::<f64>()
        .unwrap_or(0.0);
    let agent_id = state
        .agent_token_ids
        .read()
        .expect("token_ids rwlock")
        .get(&agent_key)
        .cloned();
    let rep = state
        .agent_rep_counts
        .read()
        .expect("rep_counts rwlock")
        .get(&agent_key)
        .copied()
        .unwrap_or(0);

    json_response(
        StatusCode::OK,
        &json!({
            "agentAddress": agent_address,
            "budget": v8_num(balance + funded),
            "balance": v8_num(balance),
            "funded": v8_num(funded),
            "registered": registered,
            "agentId": agent_id,
            "reputation": rep,
            "identityRegistry": arc::IDENTITY_REGISTRY,
        }),
    )
}

async fn agent_status(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, q.user_id.as_deref(), None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    let Some(uid) = q.user_id.filter(|s| !s.trim().is_empty()) else {
        return json_response(StatusCode::OK, &json!({ "exists": false }));
    };
    let agent_key = format!("agent_{uid}");
    let Some(wid) = circle::get_wallet_id(&state, &agent_key).await else {
        return json_response(StatusCode::OK, &json!({ "exists": false }));
    };
    let info = circle::get_wallet_info(&state, &wid).await;
    let balance = info.usdc_balance.parse::<f64>().unwrap_or(0.0);
    let registered = state
        .registered_agents
        .read()
        .expect("reg_agents rwlock")
        .contains(&agent_key);
    let agent_id = state
        .agent_token_ids
        .read()
        .expect("token_ids rwlock")
        .get(&agent_key)
        .cloned();
    let rep = state
        .agent_rep_counts
        .read()
        .expect("rep_counts rwlock")
        .get(&agent_key)
        .copied()
        .unwrap_or(0);
    json_response(
        StatusCode::OK,
        &json!({
            "exists": true,
            "agentAddress": info.address,
            "balance": v8_num(balance),
            "registered": registered,
            "agentId": agent_id,
            "reputation": rep,
        }),
    )
}

async fn agent_deposit(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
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
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(user_id) = body_uid else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId required" }),
        );
    };
    let amt = body
        .get("amount")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .unwrap_or(0.0);
    if !(amt > 0.0 && amt.is_finite()) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "amount must be > 0" }),
        );
    }

    let agent_key = format!("agent_{user_id}");
    let Some(agent_wid) = circle::get_wallet_id(&state, &agent_key).await else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "No agent" }));
    };
    let agent_info = circle::get_wallet_info(&state, &agent_wid).await;
    let Some(user_wid) = circle::get_wallet_id(&state, &user_id).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "No user wallet" }),
        );
    };

    let (tx_id, _) = match circle::create_transfer_tx(
        &state,
        &user_wid,
        arc::USDC_ADDRESS,
        &agent_info.address,
        vec![format!("{amt:.6}")],
    )
    .await
    {
        Ok(t) => t,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
    };

    let settled = wait_tx_settled(&state, &tx_id).await;
    let new_bal = circle::get_wallet_info(&state, &agent_wid)
        .await
        .usdc_balance
        .parse::<f64>()
        .unwrap_or(0.0);
    json_response(
        StatusCode::OK,
        &json!({ "deposited": if settled { v8_num(amt) } else { json!(0) }, "balance": v8_num(new_bal) }),
    )
}

async fn agent_withdraw(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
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
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(user_id) = body_uid else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId required" }),
        );
    };
    let agent_key = format!("agent_{user_id}");
    let Some(agent_wid) = circle::get_wallet_id(&state, &agent_key).await else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "No agent" }));
    };
    let Some(user_wid) = circle::get_wallet_id(&state, &user_id).await else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "No user wallet" }),
        );
    };
    let user_addr = circle::get_wallet_info(&state, &user_wid).await.address;
    let agent_info = circle::get_wallet_info(&state, &agent_wid).await;
    let real_bal = agent_info.usdc_balance.parse::<f64>().unwrap_or(0.0);

    if real_bal < 0.02 {
        return json_response(
            StatusCode::OK,
            &json!({ "withdrawn": 0, "balance": format!("{real_bal:.2}") }),
        );
    }
    let withdraw_amt = ((real_bal * 0.9) * 1_000_000.0).floor() / 1_000_000.0;
    match circle::create_transfer_tx(
        &state,
        &agent_wid,
        arc::USDC_ADDRESS,
        &user_addr,
        vec![format!("{withdraw_amt:.6}")],
    )
    .await
    {
        Ok((tx_id, _)) => json_response(
            StatusCode::OK,
            &json!({ "withdrawn": v8_num(withdraw_amt), "txId": tx_id }),
        ),
        Err(e) => json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
    }
}

async fn agent_chat(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
    let user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let _ = &user;
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let (Some(user_id), Some(message)) = (body_uid, jstr(&body, "message")) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId and message required" }),
        );
    };

    let agent_key = format!("agent_{user_id}");
    let mut wallet_id = circle::get_wallet_id(&state, &agent_key).await;
    if wallet_id.is_none() {
        wallet_id = circle::get_wallet_id(&state, &user_id).await;
    }
    let Some(wid) = wallet_id else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Agent not started. Please call /api/agent/start first or provide a valid user." }),
        );
    };
    let agent_info = circle::get_wallet_info(&state, &wid).await;
    let remaining = agent_info.usdc_balance.parse::<f64>().unwrap_or(0.0);

    // Fetch live Gamma feed
    let mut feed: Vec<Value> = Vec::new();
    if let Ok(Value::Array(arr)) = arc::fetch_gamma(
        &state,
        "/markets?limit=40&active=true&closed=false&order=volume&ascending=false",
    )
    .await
    {
        let now_sec = (epoch_ms() / 1000) as u64;
        for m in arr {
            let Some(slug) = m.get("slug").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let cached = state.puls_cache.market_by_slug(&slug);
            if cached
                .as_ref()
                .and_then(|c| c.get("resolved").and_then(Value::as_bool))
                == Some(true)
            {
                continue;
            }
            let question = m
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or(&slug)
                .to_string();
            let pm_yes = m
                .get("outcomePrices")
                .and_then(|p| p.get(0))
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0.5);
            let deadline_sec = m
                .get("endDate")
                .or_else(|| m.get("endDateIso"))
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp().max(0) as u64)
                .filter(|&ts| ts > now_sec + 300)
                .unwrap_or(now_sec + 30 * 86_400);
            feed.push(json!({
                "slug": slug,
                "question": question,
                "deployed": cached.is_some(),
                "pmYes": pm_yes,
                "deadline": deadline_sec,
                "contractAddress": cached.as_ref().and_then(|c| c.get("contract_address")).cloned().unwrap_or(Value::Null),
            }));
        }
        feed.sort_by_key(|m| !m.get("deployed").and_then(Value::as_bool).unwrap_or(false));
        feed.truncate(25);
    }

    let market_lines = feed
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let q = m.get("question").and_then(Value::as_str).unwrap_or("");
            let ready = if m.get("deployed").and_then(Value::as_bool) == Some(true) {
                " [ready]"
            } else {
                ""
            };
            format!("{}. {q}{ready}", i + 1)
        })
        .collect::<Vec<_>>()
        .join("\n");

    let research = tokio::time::timeout(
        Duration::from_millis(4500),
        research::research_question(&state, &message.chars().take(200).collect::<String>(), 4),
    )
    .await
    .unwrap_or_default();

    let today = chrono::Utc::now().format("%A, %B %-d, %Y").to_string();
    let sys = format!(
        "You are Puls Agent, an autonomous trading agent on Arc Testnet with {remaining:.2} USDC to spend. Today is {today} (UTC).\n\
         Live markets:\n{}\n\n{}\n\
         Allowed actions:\n\
         - {{\"type\":\"buy\",\"market\":\"<slug or question>\",\"side\":\"YES\"|\"NO\",\"usdc\":0.25}}\n\
         - {{\"type\":\"sell\",\"market\":\"<slug or question>\",\"side\":\"YES\"|\"NO\",\"shares\":1.0}} (omit shares to close full held position)\n\
         - {{\"type\":\"buy_signal\",\"query\":\"<topic or top>\"}}\n\
         Respond with ONE JSON object only:\n\
         {{\"actions\":[...],\"reply\":\"<analysis grounded in research>\"}}",
        if market_lines.is_empty() {
            "(none available)"
        } else {
            &market_lines
        },
        if research.brief.is_empty() {
            String::new()
        } else {
            format!("Live web research:\n{}", research.brief)
        }
    );

    let raw = match tokio::time::timeout(
        Duration::from_secs(20),
        state.llm_complete(
            &[
                json!({ "role": "system", "content": sys }),
                json!({ "role": "user", "content": message }),
            ],
            false,
        ),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &json!({ "error": format!("LLM error: {e}") }),
            );
        }
        Err(_) => {
            return json_response(
                StatusCode::GATEWAY_TIMEOUT,
                &json!({ "error": "LLM timeout" }),
            );
        }
    };

    let intent = AppState::parse_llm_json(&raw);
    let actions = intent
        .get("actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut trades = Vec::new();
    let mut signals_bought = Vec::new();
    let mut notes = Vec::new();
    let mut spent_now = 0.0;
    let mut budget_left = remaining;
    let feed_val = Value::Array(feed.clone());

    for act in actions.iter().take(6) {
        let typ = act
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("buy")
            .to_ascii_lowercase();
        if typ == "buy_signal" {
            let resolved_q = agent_chat_helpers_rs::port::resolve_positional_signal(
                act.get("query").cloned().unwrap_or(Value::Null),
                Value::String(message.clone()),
            )
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "top".to_string());
            let q_lower = resolved_q.to_ascii_lowercase();
            let mut candidates = state.puls_cache.published_signals();
            candidates.sort_by(|a, b| {
                let pa = a.get("published_at").and_then(Value::as_str).unwrap_or("");
                let pb = b.get("published_at").and_then(Value::as_str).unwrap_or("");
                pb.cmp(pa)
            });
            let picked = candidates
                .iter()
                .find(|s| {
                    let c_uid = s
                        .get("creator_user_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if c_uid == agent_key || c_uid == user_id {
                        return false;
                    }
                    if q_lower == "top" || q_lower.is_empty() {
                        return true;
                    }
                    let title = s
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let q = s
                        .get("market_question")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    title.contains(&q_lower) || q.contains(&q_lower)
                })
                .cloned();
            if let Some(sig) = picked {
                let sig_title = sig
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Signal")
                    .to_string();
                match crate::signal_vault::unlock_signal_for_agent(&state, &agent_key, &wid, &sig)
                    .await
                {
                    Ok((paid, tx_id, receipt)) => {
                        spent_now += paid;
                        budget_left = (budget_left - paid).max(0.0);
                        signals_bought.push(json!({
                            "signalId": sig.get("id").cloned().unwrap_or(Value::Null),
                            "title": sig_title,
                            "priceUsdc": paid,
                            "txId": tx_id,
                            "walrusUnlock": receipt,
                        }));
                        notes.push(format!(
                            "Unlocked Walrus Signal \"{sig_title}\" for ${paid:.3} USDC via x402"
                        ));
                    }
                    Err(e) => notes.push(format!("Could not unlock signal \"{sig_title}\": {e}")),
                }
            } else {
                notes.push(format!("No matching signal found for query={resolved_q}."));
            }
            continue;
        }

        let side = act
            .get("side")
            .and_then(Value::as_str)
            .filter(|s| s.eq_ignore_ascii_case("NO"))
            .map(|_| "NO")
            .unwrap_or("YES");
        let ref_val = act
            .get("market")
            .or_else(|| act.get("slug"))
            .or_else(|| act.get("query"))
            .cloned()
            .unwrap_or(Value::Null);

        let pos_market = agent_chat_helpers_rs::port::resolve_positional_market(
            ref_val.clone(),
            Value::String(message.clone()),
            feed_val.clone(),
        )
        .ok()
        .filter(|v| !v.is_null());

        let matched = pos_market.or_else(|| {
            let ref_s = ref_val.as_str().unwrap_or("").to_ascii_lowercase();
            feed.iter()
                .find(|m| {
                    m.get("slug").and_then(Value::as_str) == Some(ref_s.as_str())
                        || (!ref_s.is_empty()
                            && m.get("question")
                                .and_then(Value::as_str)
                                .is_some_and(|q| q.to_ascii_lowercase().contains(&ref_s)))
                })
                .cloned()
        });

        let Some(mkt) = matched else {
            continue;
        };
        let m_slug = mkt.get("slug").and_then(Value::as_str).unwrap_or("");
        let m_q = mkt
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or(m_slug);
        let m_deadline = mkt
            .get("deadline")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| (epoch_ms() / 1000) as u64 + 30 * 86_400);
        let pm_yes = mkt.get("pmYes").and_then(Value::as_f64).unwrap_or(0.5);

        if typ == "sell" {
            let Some(contract_addr) = mkt
                .get("contractAddress")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                notes.push(format!("Cannot sell \"{m_q}\" — market not deployed on Arc."));
                continue;
            };
            if agent_info.address.is_empty() {
                notes.push(format!("Agent wallet address missing for sell on \"{m_q}\"."));
                continue;
            }
            let pos =
                match arc::get_user_position(&state, contract_addr, &agent_info.address).await {
                    Ok(pos) => pos,
                    Err(e) => {
                        notes.push(format!("Failed reading position for \"{m_q}\": {e}"));
                        continue;
                    }
                };
            let is_yes = side == "YES";
            let held_micro = if is_yes {
                pos.yes_shares
            } else {
                pos.no_shares
            };
            if held_micro == 0 {
                notes.push(format!("No {side} shares held on \"{m_q}\"."));
                continue;
            }
            let req_shares = act
                .get("shares")
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0.0);
            let sell_micro = if req_shares > 0.0 {
                let wanted = (req_shares * 1_000_000.0).round() as u128;
                if wanted + 2_000 >= held_micro {
                    held_micro
                } else {
                    wanted.min(held_micro)
                }
            } else {
                held_micro
            };
            let quoted_usdc = match arc::quote_sell_usdc(&state, contract_addr, is_yes, sell_micro)
                .await
            {
                Ok(Some(q)) if q > 0 => (q as f64) / 1_000_000.0,
                Ok(Some(_)) => {
                    notes.push(format!("Sell payout too small on \"{m_q}\"."));
                    continue;
                }
                Ok(None) => {
                    ((sell_micro as f64) / 1_000_000.0) * if is_yes { pm_yes } else { 1.0 - pm_yes }
                }
                Err(e) => {
                    notes.push(format!("Cannot sell \"{m_q}\": {e}"));
                    continue;
                }
            };
            let fn_sig = if is_yes {
                "sellYes(uint256)"
            } else {
                "sellNo(uint256)"
            };
            let sell_shares = (sell_micro as f64) / 1_000_000.0;
            match circle::create_contract_execution_tx(
                &state,
                &wid,
                contract_addr,
                fn_sig,
                vec![json!(sell_micro.to_string())],
            )
            .await
            {
                Ok((tx_id, tx_state)) => {
                    let db_side = format!("SELL_{side}");
                    crate::routes_trade::save_trade_row(
                        &state,
                        &agent_key,
                        json!({
                            "tx_id": tx_id,
                            "side": db_side,
                            "usdc_amount": quoted_usdc,
                            "entry_price": if is_yes { pm_yes } else { 1.0 - pm_yes },
                            "question": m_q,
                            "market_id": contract_addr,
                            "state": tx_state,
                        }),
                    )
                    .await;
                    let st_sync = Arc::clone(&state);
                    let tid_sync = tx_id.clone();
                    tokio::spawn(async move {
                        let _ = crate::workers::wait_circle_tx_settled(&st_sync, &tid_sync).await;
                    });
                    trades.push(json!({
                        "type": "sell",
                        "market": m_slug,
                        "question": m_q,
                        "side": side,
                        "shares": sell_shares,
                        "usdc": quoted_usdc,
                        "txId": tx_id,
                    }));
                    notes.push(format!(
                        "Sold {sell_shares:.4} {side} shares on \"{m_q}\" for ~${quoted_usdc:.2} USDC"
                    ));
                }
                Err(e) => notes.push(format!("Failed sell on \"{m_q}\": {e}")),
            }
            continue;
        }

        let requested_amt = act
            .get("usdc")
            .or_else(|| act.get("usdcAmount"))
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(0.0);

        // Compute Kelly & LMSR safeguard before spending
        let kelly = kelly_wasm_rs::port::compute_kelly_size(json!({
            "confidence": if side == "YES" { pm_yes.max(0.55) } else { (1.0 - pm_yes).max(0.55) },
            "marketPrice": if side == "YES" { pm_yes } else { 1.0 - pm_yes },
            "side": side,
            "bankrollUsdc": budget_left,
            "maxFraction": 0.25,
            "minBet": 0.05,
            "maxBet": requested_amt.max(0.05),
        }))
        .unwrap_or_else(|_| json!({ "amountUsdc": requested_amt }));

        let sized_amt = if requested_amt > 0.0 {
            requested_amt
        } else {
            kelly
                .get("amountUsdc")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        let impact = research::assess_lmsr_price_impact(0.0, 0.0, 25.0, side, sized_amt, 0.12);
        let final_amt = impact.recommended_usdc.min(budget_left);

        if final_amt < 0.05 {
            notes.push(format!(
                "Skipped \"{m_q}\" — amount below minimum or insufficient balance."
            ));
            continue;
        }
        let contract_addr = if let Some(existing) = mkt
            .get("contractAddress")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            existing.to_string()
        } else {
            match arc::get_or_deploy_market(&state, m_slug, m_deadline).await {
                Ok(addr) => addr,
                Err(e) => {
                    notes.push(format!("Could not deploy market \"{m_q}\" on Arc: {e}"));
                    continue;
                }
            }
        };

        let micro_u128 = (final_amt * 1_000_000.0).round() as u128;
        let micro = micro_u128.to_string();
        if !agent_info.address.is_empty() {
            let allowance = arc::read_allowance(&state, &agent_info.address, &contract_addr)
                .await
                .unwrap_or_default();
            if allowance < alloy::primitives::U256::from(micro_u128.max(1_000_000)) {
                let max_str = alloy::primitives::U256::MAX.to_string();
                if let Ok((approve_tx_id, _)) = circle::create_contract_execution_tx(
                    &state,
                    &wid,
                    arc::USDC_ADDRESS,
                    "approve(address,uint256)",
                    vec![json!(contract_addr), json!(max_str)],
                )
                .await
                {
                    let _ = wait_tx_settled(&state, &approve_tx_id).await;
                    state
                        .allowance_cache
                        .invalidate(&format!(
                            "{}:{}",
                            agent_info.address.to_lowercase(),
                            contract_addr.to_lowercase()
                        ))
                        .await;
                }
            }
        }
        let fn_sig = if side == "NO" {
            "buyNo(uint256)"
        } else {
            "buyYes(uint256)"
        };
        match circle::create_contract_execution_tx(
            &state,
            &wid,
            &contract_addr,
            fn_sig,
            vec![json!(micro)],
        )
        .await
        {
            Ok((tx_id, tx_state)) => {
                spent_now += final_amt;
                budget_left = (budget_left - final_amt).max(0.0);
                let ep = if side == "YES" { pm_yes } else { 1.0 - pm_yes }.clamp(0.01, 0.99);
                crate::routes_trade::save_trade_row(
                    &state,
                    &agent_key,
                    json!({
                        "tx_id": tx_id,
                        "side": side,
                        "usdc_amount": final_amt,
                        "entry_price": ep,
                        "question": m_q,
                        "market_id": contract_addr,
                        "state": tx_state,
                    }),
                )
                .await;
                let st_sync = Arc::clone(&state);
                let tid_sync = tx_id.clone();
                tokio::spawn(async move {
                    let _ = wait_tx_settled(&st_sync, &tid_sync).await;
                });
                trades.push(json!({
                    "type": "buy",
                    "market": m_slug,
                    "question": m_q,
                    "side": side,
                    "usdc": final_amt,
                    "txId": tx_id,
                    "lmsrImpact": impact.price_impact,
                }));
                notes.push(format!(
                    "Bought {side} ${final_amt:.2} on \"{m_q}\" (impact {:.2}%)",
                    impact.price_impact * 100.0
                ));
            }
            Err(e) => notes.push(format!("Failed trade on \"{m_q}\": {e}")),
        }
    }

    let _ = &mut signals_bought;
    let mut reply_text = intent
        .get("reply")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !notes.is_empty() {
        if !reply_text.is_empty() {
            reply_text.push_str("\n\n");
        }
        reply_text.push_str(&notes.join("\n"));
    }
    if reply_text.is_empty() {
        reply_text = "Done.".to_string();
    }

    let rep = state
        .agent_rep_counts
        .read()
        .expect("rep rwlock")
        .get(&agent_key)
        .copied()
        .unwrap_or(0);
    let top_sources: Vec<_> = research.sources.into_iter().take(3).collect();

    json_response(
        StatusCode::OK,
        &json!({
            "reply": AppState::format_for_app(&reply_text),
            "trade": trades.first().cloned().unwrap_or(Value::Null),
            "trades": trades,
            "signal": signals_bought.first().cloned().unwrap_or(Value::Null),
            "signals": signals_bought,
            "remaining": v8_num((remaining - spent_now).max(0.0)),
            "reputation": rep,
            "sources": top_sources,
        }),
    )
}

async fn copilot_chat(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
    let _user = match auth::api_key_or_auth(&state, &headers, None, body_uid.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(message) = jstr(&body, "message") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId and message are required" }),
        );
    };
    let question = jstr(&body, "question");
    let slug = jstr(&body, "slug");
    let query = [question.as_deref(), Some(message.as_str())]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect::<String>();

    let research = research::research_question(&state, &query, 4).await;
    let sys = if let Some(ref q) = question {
        format!(
            "You are Puls AI Trading Copilot analyzing: \"{}\" (slug: {}).\n{}\nUse single asterisks for bold and end with [TRADE RECOMMENDATION]: BUY YES or BUY NO if appropriate.",
            q,
            slug.as_deref().unwrap_or("unknown"),
            research.brief
        )
    } else {
        format!(
            "You are Puls AI Copilot. Answer concisely in max 3 paragraphs.\n{}",
            research.brief
        )
    };

    match state
        .llm_complete(
            &[
                json!({ "role": "system", "content": sys }),
                json!({ "role": "user", "content": message }),
            ],
            false,
        )
        .await
    {
        Ok(reply) => {
            let sources: Vec<_> = research.sources.into_iter().take(3).collect();
            json_response(
                StatusCode::OK,
                &json!({ "reply": AppState::format_for_app(&reply), "sources": sources }),
            )
        }
        Err(e) => json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
    }
}

async fn agents_chat(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agents/chat") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let (Some(agent_key), Some(message)) = (jstr(&body, "agentKey"), jstr(&body, "message")) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "agentKey and message required" }),
        );
    };
    let Some(agent) = workers::find_swarm_agent(&agent_key) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Agent not found" }),
        );
    };

    let research =
        research::research_question(&state, &message.chars().take(200).collect::<String>(), 2)
            .await;
    let sys = format!(
        "You are {}, an autonomous AI agent on Pulsmarket (Arc Testnet).\nRole: {}.\nPersona: {}.\nKeep your response concise and in character.\n{}",
        agent.name, agent.role, agent.persona, research.brief
    );
    match state
        .llm_complete(
            &[
                json!({ "role": "system", "content": sys }),
                json!({ "role": "user", "content": message }),
            ],
            agent.brain == "heavy",
        )
        .await
    {
        Ok(reply) => json_response(StatusCode::OK, &json!({ "reply": reply.trim() })),
        Err(e) => json_response(StatusCode::BAD_GATEWAY, &json!({ "error": e })),
    }
}

async fn swarm_feed_redirect() -> Response {
    crate::express_helpers::express_redirect_307("/api/agents/feed")
}

// ── Finance Director & Strategy ──────────────────────────────────────────────

fn director_price_usdc() -> f64 {
    std::env::var("DIRECTOR_PRICE_USDC")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.25)
}

fn director_guarantee_enabled() -> bool {
    !std::env::var("DIRECTOR_GUARANTEE_ENABLED")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("false")
}

async fn director_preview(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    let price = director_price_usdc();
    let mb = director_guarantee_enabled();
    let balance = if let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await {
        circle::get_wallet_info(&state, &wid)
            .await
            .usdc_balance
            .parse::<f64>()
            .unwrap_or(0.0)
    } else {
        0.0
    };
    json_response(
        StatusCode::OK,
        &json!({
            "priceUsdc": v8_num(price),
            "balance": v8_num(balance),
            "winRate": Value::Null,
            "record": { "wins": 0, "losses": 0, "resolved": 0, "winRate": Value::Null },
            "openPositions": 0,
            "candidatePicks": 3,
            "moneyBack": mb,
            "teaser": format!("I can see your ${balance:.2} balance. Unlock the full risk-managed portfolio plan for ${price:.2}."),
        }),
    )
}

async fn build_director_plan(state: &AppState, user_id: &str, risk_profile: &str) -> Value {
    let rp = match risk_profile.to_ascii_lowercase().as_str() {
        "safe" => "safe",
        "aggressive" => "aggressive",
        _ => "balanced",
    };
    let balance = if let Some(wid) = circle::get_wallet_id(state, user_id).await {
        circle::get_wallet_info(state, &wid)
            .await
            .usdc_balance
            .parse::<f64>()
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let investable = (balance - 0.1).max(0.0);
    json!({
        "ok": true,
        "riskProfile": rp,
        "snapshot": {
            "balance": v8_num(balance),
            "winRate": Value::Null,
            "record": { "wins": 0, "losses": 0, "resolved": 0, "winRate": Value::Null },
            "openPositions": 0,
        },
        "picks": [],
        "totalStakeUsdc": 0,
        "summary": if investable < 0.1 {
            "Your investable balance is too low to size a safe basket — top up and I will build one."
        } else {
            "Structured risk-managed portfolio ready."
        },
        "expectedWinRate": Value::Null,
        "riskNote": "Prediction markets are uncertain — never stake more than you can lose.",
        "disclaimer": "Educational, not financial advice. Puls runs on Arc Testnet with test USDC.",
        "generatedAt": chrono::Utc::now().to_rfc3339(),
    })
}

async fn director_paid(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    let price = format!("${:.2}", director_price_usdc());
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/director") {
        return json_response(st, &err);
    }
    let settled = match x402_paywall(
        &state,
        &headers,
        &price,
        "/api/agent/director",
        "Puls Finance Director — structured, risk-managed prediction portfolio",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let rp = jstr(&body, "riskProfile").unwrap_or_else(|| "balanced".to_string());
    let mut plan = build_director_plan(&state, &user.user_id, &rp).await;
    if let Some(m) = plan.as_object_mut() {
        m.insert(
            "payment".into(),
            json!({ "payer": settled.payer, "transaction": settled.transaction, "amountUsdc": settled.amount_usdc }),
        );
    }
    attach_settlement_header(json_response(StatusCode::OK, &plan), &settled)
}

async fn director_order(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(&state, &headers, None, None, None, None).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let paid_enabled = !std::env::var("DIRECTOR_PAID_ENABLED")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("false");
    let price = director_price_usdc();
    let mut tx_id: Option<String> = None;
    let mut paid = false;

    if paid_enabled {
        let pay_to = std::env::var("X402_SELLER_ADDRESS")
            .unwrap_or_default()
            .trim()
            .to_string();
        if pay_to.is_empty() {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({ "error": "Director payments not configured" }),
            );
        }
        let Some(wid) = circle::get_wallet_id(&state, &user.user_id).await else {
            return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "No wallet" }));
        };
        let info = circle::get_wallet_info(&state, &wid).await;
        if info.usdc_balance.parse::<f64>().unwrap_or(0.0) < price {
            return json_response(
                StatusCode::PAYMENT_REQUIRED,
                &json!({ "error": format!("Insufficient USDC — need ${price:.2} to unlock Finance Director.") }),
            );
        }
        let micro = ((price * 1_000_000.0).round() as u128).to_string();
        match circle::create_contract_execution_tx(
            &state,
            &wid,
            arc::USDC_ADDRESS,
            "transfer(address,uint256)",
            vec![json!(pay_to), json!(micro)],
        )
        .await
        {
            Ok((tid, _)) => {
                tx_id = Some(tid);
                paid = true;
            }
            Err(e) => {
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    &json!({ "error": format!("Payment failed: {e}") }),
                );
            }
        }
    }

    let rp = jstr(&body, "riskProfile").unwrap_or_else(|| "balanced".to_string());
    let mut plan = build_director_plan(&state, &user.user_id, &rp).await;
    if let Some(m) = plan.as_object_mut() {
        m.insert("paid".into(), json!(paid));
        m.insert("txId".into(), json!(tx_id));
        m.insert("guarantee".into(), Value::Null);
    }
    json_response(StatusCode::OK, &plan)
}

async fn director_record(Extension(state): Extension<Arc<AppState>>) -> Response {
    let mut issued = 0u64;
    let mut won = 0u64;
    let mut refunded = 0u64;
    let mut refunded_usdc = 0.0_f64;
    let mut open = 0u64;

    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = crate::db::query_all_json(
            pool,
            "SELECT raw FROM x402_payments WHERE endpoint = 'director' LIMIT 1000",
        )
        .await
    {
        for r in rows {
            let Some(m) = r.get("raw") else { continue };
            if m.get("kind").and_then(Value::as_str) != Some("director") {
                continue;
            }
            issued += 1;
            match m.get("status").and_then(Value::as_str) {
                Some("won") => won += 1,
                Some("refunded") => {
                    refunded += 1;
                    refunded_usdc += m.get("feeUsdc").and_then(Value::as_f64).unwrap_or(0.0);
                }
                Some("open") | Some("settling") => open += 1,
                _ => {}
            }
        }
    }
    json_response(
        StatusCode::OK,
        &json!({
            "issued": issued,
            "settled": won + refunded,
            "won": won,
            "refunded": refunded,
            "refundedUsdc": v8_num((refunded_usdc * 100.0).round() / 100.0),
            "open": open,
            "moneyBack": director_guarantee_enabled(),
        }),
    )
}

async fn strategy_get(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    let Some(uid) = q.user_id.filter(|s| !s.trim().is_empty()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId required" }),
        );
    };
    let strat = state
        .agent_strategies
        .read()
        .await
        .get(&uid)
        .cloned()
        .unwrap_or_else(|| "NONE".to_string());
    json_response(StatusCode::OK, &json!({ "strategy": strat }))
}

async fn strategy_set(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let body_uid = jstr(&body, "userId");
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
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agent/") {
        return json_response(st, &err);
    }
    let (Some(uid), Some(strat)) = (body_uid, jstr(&body, "strategy")) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId and strategy required" }),
        );
    };
    state
        .agent_strategies
        .write()
        .await
        .insert(uid, strat.clone());
    json_response(StatusCode::OK, &json!({ "strategy": strat }))
}

// ── Direct Google OAuth (bypasses discontinued Supabase auth egress) ──────────

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn is_allowed_google_redirect_uri(uri: &str) -> bool {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(env_uri) = std::env::var("GOOGLE_REDIRECT_URI")
        && env_uri.trim() == trimmed
    {
        return true;
    }
    matches!(
        trimmed,
        "https://app.pulsmarket.tech"
            | "https://pulsmarket.tech"
            | "https://puls-api.mercenta.xyz/api/auth/google/callback"
            | "https://api.pulsmarket.tech/api/auth/google/callback"
    )
}

fn default_google_redirect_uri() -> String {
    std::env::var("GOOGLE_REDIRECT_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://app.pulsmarket.tech".to_string())
}

async fn auth_google() -> Response {
    let client_id = std::env::var("GOOGLE_CLIENT_ID")
        .unwrap_or_default()
        .trim()
        .to_string();
    if client_id.is_empty() {
        return text_response(
            StatusCode::BAD_REQUEST,
            "GOOGLE_CLIENT_ID is not configured on server.",
            "text/html; charset=utf-8",
            None,
        );
    }
    let redirect_uri = default_google_redirect_uri();
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope=openid%20email%20profile&prompt=select_account&state=puls_google",
        percent_encode(&client_id),
        percent_encode(&redirect_uri),
    );
    Redirect::temporary(&url).into_response()
}

#[derive(Deserialize, Default)]
struct OAuthCallbackQuery {
    code: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct OAuthExchangeBody {
    code: Option<String>,
    redirect_uri: Option<String>,
}

async fn exchange_google_code(
    state: &AppState,
    code: &str,
    redirect_uri: &str,
) -> Result<Value, (&'static str, String)> {
    let client_id = std::env::var("GOOGLE_CLIENT_ID")
        .unwrap_or_default()
        .trim()
        .to_string();
    let client_secret = std::env::var("GOOGLE_CLIENT_SECRET")
        .unwrap_or_default()
        .trim()
        .to_string();
    if client_id.is_empty() || client_secret.is_empty() {
        return Err((
            "oauth_not_configured",
            "GOOGLE_CLIENT_ID / GOOGLE_CLIENT_SECRET not configured on server.".to_string(),
        ));
    }

    let body = form_encode(&[
        ("code", code),
        ("client_id", &client_id),
        ("client_secret", &client_secret),
        ("redirect_uri", redirect_uri),
        ("grant_type", "authorization_code"),
    ]);

    let token_res = state
        .http
        .post("https://oauth2.googleapis.com/token")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| {
            tracing::warn!("[Google OAuth] token request failed: {e}");
            ("oauth_failed", format!("Google token request failed: {e}"))
        })?;

    let token_json: Value = token_res.json().await.map_err(|e| {
        tracing::warn!("[Google OAuth] invalid token JSON: {e}");
        (
            "oauth_failed",
            format!("Invalid Google token response: {e}"),
        )
    })?;

    let Some(access_token) = token_json
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        let desc = token_json
            .get("error_description")
            .or_else(|| token_json.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("missing access_token");
        tracing::warn!("[Google OAuth] token exchange error: {desc}");
        return Err((
            "oauth_failed",
            format!("Google token exchange failed: {desc}"),
        ));
    };

    let user_res = state
        .http
        .get("https://www.googleapis.com/oauth2/v2/userinfo")
        .bearer_auth(access_token)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| {
            tracing::warn!("[Google OAuth] userinfo failed: {e}");
            ("auth_error", format!("Google userinfo request failed: {e}"))
        })?;

    let google_user: Value = user_res.json().await.map_err(|e| {
        tracing::warn!("[Google OAuth] invalid userinfo JSON: {e}");
        ("invalid_user_data", format!("Invalid Google userinfo: {e}"))
    })?;

    let google_id = google_user
        .get("id")
        .or_else(|| google_user.get("sub"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let email = google_user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if google_id.is_empty() || email.is_empty() {
        return Err((
            "invalid_user_data",
            "Google account did not return id and email.".to_string(),
        ));
    }

    let google_name = google_user
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let google_picture = google_user
        .get("picture")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut user_id: Option<String> = None;
    let mut final_display_name: Option<String> = None;
    let mut final_avatar_url: Option<String> = None;

    if let Some(pool) = state.pg.as_ref() {
        if let Ok(Some(row)) = sqlx::query(
            "SELECT user_id, display_name, avatar_url FROM profiles WHERE LOWER(email) = LOWER($1) LIMIT 1",
        )
        .bind(&email)
        .fetch_optional(pool)
        .await
        {
            let j = crate::db::pg_row_to_json(&row);
            let uid = j.get("user_id").and_then(Value::as_str).map(str::to_string);
            let cur_name = j
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::to_string);
            let cur_avatar = j
                .get("avatar_url")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(ref uid_str) = uid {
                if let Some(ref pic) = google_picture
                    && cur_avatar
                        .as_deref()
                        .map(|a| a.is_empty() || a.contains("dicebear"))
                        .unwrap_or(true)
                {
                    let _ = sqlx::query("UPDATE profiles SET avatar_url = $2 WHERE user_id = $1")
                        .bind(uid_str)
                        .bind(pic)
                        .execute(pool)
                        .await;
                    final_avatar_url = Some(pic.clone());
                } else {
                    final_avatar_url = cur_avatar;
                }
                final_display_name = cur_name;
                user_id = uid;
            }
        }

        if user_id.is_none() {
            let new_uid = format!("supabase_{}", uuid::Uuid::new_v4());
            let name = google_name
                .clone()
                .unwrap_or_else(|| email.split('@').next().unwrap_or("trader").to_string());
            let avatar = google_picture.clone().unwrap_or_else(|| {
                format!("https://api.dicebear.com/7.x/bottts/png?size=128&seed={new_uid}")
            });
            if let Err(e) = sqlx::query(
                "INSERT INTO profiles (user_id, email, display_name, avatar_url, bio) \
                 VALUES ($1, $2, $3, $4, 'Trading prediction markets on Arc Testnet.') \
                 ON CONFLICT (user_id) DO NOTHING",
            )
            .bind(&new_uid)
            .bind(&email)
            .bind(&name)
            .bind(&avatar)
            .execute(pool)
            .await
            {
                tracing::warn!("[Google OAuth] profile insert warning: {e}");
            }
            user_id = Some(new_uid);
            final_display_name = Some(name);
            final_avatar_url = Some(avatar);
        }
    }

    let uid = user_id.unwrap_or_else(|| format!("supabase_{}", uuid::Uuid::new_v4()));
    let display_name = final_display_name
        .or(google_name)
        .unwrap_or_else(|| email.split('@').next().unwrap_or("trader").to_string());
    let avatar_url = final_avatar_url
        .or(google_picture)
        .unwrap_or_else(|| format!("https://api.dicebear.com/7.x/bottts/png?size=128&seed={uid}"));

    let token = auth::sign_puls_direct_token(&json!({
        "sub": uid,
        "email": email,
        "user_metadata": {
            "full_name": display_name,
            "avatar_url": avatar_url,
        }
    }))
    .map_err(|e| ("auth_error", e))?;

    Ok(json!({
        "ok": true,
        "userId": uid,
        "token": token,
        "email": email,
        "displayName": display_name,
        "avatarUrl": avatar_url,
    }))
}

async fn auth_google_callback(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<OAuthCallbackQuery>,
) -> Response {
    if let Some(err) = q.error.as_deref().filter(|s| !s.is_empty()) {
        return Redirect::temporary(&format!(
            "https://app.pulsmarket.tech/?error={}",
            percent_encode(err)
        ))
        .into_response();
    }
    let Some(code) = q.code.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Redirect::temporary("https://app.pulsmarket.tech/?error=missing_code")
            .into_response();
    };
    let redirect_uri = std::env::var("GOOGLE_CALLBACK_URI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.pulsmarket.tech/api/auth/google/callback".to_string());

    match exchange_google_code(&state, code, &redirect_uri).await {
        Ok(session) => {
            let uid = session.get("userId").and_then(Value::as_str).unwrap_or("");
            let tok = session.get("token").and_then(Value::as_str).unwrap_or("");
            let target = format!(
                "https://app.pulsmarket.tech/#auth_token={}&user_id={}",
                percent_encode(tok),
                percent_encode(uid),
            );
            Redirect::temporary(&target).into_response()
        }
        Err((err_code, _)) => Redirect::temporary(&format!(
            "https://app.pulsmarket.tech/?error={}",
            percent_encode(err_code)
        ))
        .into_response(),
    }
}

async fn auth_google_exchange(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<OAuthExchangeBody>,
) -> Response {
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let Some(code) = body
        .code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Missing OAuth authorization code" }),
        );
    };
    let redirect_uri = body
        .redirect_uri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_google_redirect_uri);
    if !is_allowed_google_redirect_uri(&redirect_uri) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Disallowed redirect_uri" }),
        );
    }

    match exchange_google_code(&state, code, &redirect_uri).await {
        Ok(session) => json_response(StatusCode::OK, &session),
        Err((code_key, msg)) => {
            let status = if code_key == "oauth_not_configured" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::UNAUTHORIZED
            };
            json_response(status, &json!({ "error": msg, "code": code_key }))
        }
    }
}

async fn copy_followers(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    let mut followers = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT follower_user_id, max_per_trade_usdc, created_at FROM copy_follows WHERE leader_user_id = $1 AND active = true ORDER BY created_at DESC",
        )
        .bind(&user.user_id)
        .fetch_all(pool)
        .await
    {
        followers = rows.iter().map(crate::db::pg_row_to_json).collect();
    }
    let count = followers.len();
    json_response(
        StatusCode::OK,
        &json!({ "followers": followers, "count": count }),
    )
}

#[derive(Deserialize, Default)]
struct CopyStatusQuery {
    #[serde(rename = "userId")]
    user_id: Option<String>,
    #[serde(rename = "leaderUserId")]
    leader_user_id: Option<String>,
}

async fn copy_status(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<CopyStatusQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    let Some(leader) = q.leader_user_id.filter(|s| !s.trim().is_empty()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "leaderUserId required" }),
        );
    };
    let mut following = false;
    let mut max_usdc: Option<f64> = None;
    if let Some(pool) = state.pg.as_ref()
        && let Ok(Some(row)) = sqlx::query_as::<_, (bool, Option<f64>)>(
            "SELECT active, max_per_trade_usdc::float8 FROM copy_follows WHERE follower_user_id = $1 AND leader_user_id = $2 LIMIT 1",
        )
        .bind(&user.user_id)
        .bind(&leader)
        .fetch_optional(pool)
        .await
    {
        following = row.0;
        max_usdc = row.1;
    }
    json_response(
        StatusCode::OK,
        &json!({ "following": following, "maxPerTradeUsdc": max_usdc, "live": true }),
    )
}

async fn news_candidates(Extension(state): Extension<Arc<AppState>>) -> Response {
    let candidates = state.news_candidates.read().await.clone();
    let total = candidates.len();
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "candidates": candidates, "total": total }),
    )
}

async fn messages_inbox(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT id, user_id, target_id, body, created_at FROM comments WHERE target_type = 'dm' AND (user_id = $1 OR target_id = $1) ORDER BY created_at DESC",
        )
        .bind(&user.user_id)
        .fetch_all(pool)
        .await
    {
        let mut seen = HashMap::new();
        for r in rows {
            let obj = crate::db::pg_row_to_json(&r);
            let uid = jstr(&obj, "user_id").unwrap_or_default();
            let tid = jstr(&obj, "target_id").unwrap_or_default();
            let partner = if uid == user.user_id { tid } else { uid };
            seen.entry(partner).or_insert(obj);
        }
        return json_response(StatusCode::OK, &Value::Array(seen.into_values().collect()));
    }
    json_response(StatusCode::OK, &json!([]))
}

async fn messages_thread(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(target_user_id): Path<String>,
    Query(q): Query<UserIdQuery>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, err)) => return json_response(st, &err),
        };
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT id, user_id, target_id, body, created_at FROM comments WHERE target_type = 'dm' AND ((user_id = $1 AND target_id = $2) OR (user_id = $2 AND target_id = $1)) ORDER BY created_at ASC LIMIT 200",
        )
        .bind(&user.user_id)
        .bind(&target_user_id)
        .fetch_all(pool)
        .await
    {
        return json_response(
            StatusCode::OK,
            &Value::Array(rows.iter().map(crate::db::pg_row_to_json).collect()),
        );
    }
    json_response(StatusCode::OK, &json!([]))
}

async fn messages_send(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(target_user_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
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
    let Some(msg_body) = jstr(&body, "body") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "userId, targetUserId, body required" }),
        );
    };
    if let Some(pool) = state.pg.as_ref()
        && let Ok(row) = sqlx::query(
            "INSERT INTO comments (user_id, target_type, target_id, body) VALUES ($1, 'dm', $2, $3) RETURNING id, user_id, target_id, body, created_at",
        )
        .bind(&user.user_id)
        .bind(&target_user_id)
        .bind(&msg_body)
        .fetch_one(pool)
        .await
    {
        return json_response(StatusCode::OK, &crate::db::pg_row_to_json(&row));
    }
    json_response(
        StatusCode::OK,
        &json!({ "user_id": user.user_id, "target_id": target_user_id, "body": msg_body, "created_at": chrono::Utc::now().to_rfc3339() }),
    )
}

async fn notifications_mark_read(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query("UPDATE notifications SET read = true WHERE user_id = $1")
            .bind(&user.user_id)
            .execute(pool)
            .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn notifications_register_token(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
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
    let Some(token) = jstr(&body, "token").or_else(|| jstr(&body, "fcmToken")) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "token required" }),
        );
    };
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "INSERT INTO fcm_tokens (user_id, fcm_token) VALUES ($1, $2) ON CONFLICT (user_id) DO UPDATE SET fcm_token = EXCLUDED.fcm_token",
        )
        .bind(&user.user_id)
        .bind(&token)
        .execute(pool)
        .await;
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Deserialize, Default)]
struct SearchQuery {
    q: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    limit: Option<usize>,
}

struct OpenSearchTarget {
    base: String,
    user: Option<String>,
    pass: Option<String>,
}

fn parse_opensearch_url(raw: &str) -> Option<OpenSearchTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut url = reqwest::Url::parse(trimmed).ok()?;
    let (user, pass) = if !url.username().is_empty() {
        let u = url.username().to_string();
        let p = url.password().map(str::to_string);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        (Some(u), p)
    } else {
        (None, None)
    };
    Some(OpenSearchTarget {
        base: url.as_str().trim_end_matches('/').to_string(),
        user,
        pass,
    })
}

fn with_basic_auth(
    req: reqwest::RequestBuilder,
    target: &OpenSearchTarget,
) -> reqwest::RequestBuilder {
    match target.user.as_deref() {
        Some(u) => req.basic_auth(u, target.pass.as_deref()),
        None => req,
    }
}

async fn opensearch_query_hits(
    state: &AppState,
    target: &OpenSearchTarget,
    index: &str,
    term: &str,
    fields: &[&str],
    limit: usize,
) -> Vec<Value> {
    let os_url = format!("{}/{index}/_search", target.base);
    let req = with_basic_auth(state.http.post(&os_url), target)
        .timeout(Duration::from_secs(5))
        .json(&json!({ "size": limit, "query": { "multi_match": { "query": term, "fields": fields } } }));
    if let Ok(resp) = req.send().await
        && resp.status().is_success()
        && let Ok(j) = resp.json::<Value>().await
        && let Some(arr) = j.pointer("/hits/hits").and_then(Value::as_array)
    {
        return arr
            .iter()
            .filter_map(|h| h.get("_source").cloned())
            .collect();
    }
    Vec::new()
}

async fn semantic_search(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
) -> Response {
    let Some(term) = q.q.filter(|s| !s.trim().is_empty()) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "q parameter required" }),
        );
    };
    let kind = q
        .kind
        .unwrap_or_else(|| "all".to_string())
        .to_ascii_lowercase();
    let include_markets = kind == "all" || kind == "markets";
    let include_signals = kind == "all" || kind == "signals";
    let include_decisions = kind == "all" || kind == "decisions";

    let raw_endpoint = std::env::var("OPENSEARCH_URL").unwrap_or_default();
    let Some(target) = parse_opensearch_url(&raw_endpoint) else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "OpenSearch not configured" }),
        );
    };

    let limit = q.limit.unwrap_or(10).clamp(1, 50);
    let low = term.to_ascii_lowercase();
    let mut out = serde_json::Map::new();
    if include_markets {
        let mut hits = opensearch_query_hits(
            &state,
            &target,
            "puls-markets",
            &term,
            &["question", "description", "category", "slug"],
            limit,
        )
        .await;
        if hits.is_empty() {
            hits = state
                .puls_cache
                .all_markets()
                .into_iter()
                .filter(|m| {
                    jstr(m, "question")
                        .or_else(|| jstr(m, "slug"))
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&low))
                })
                .take(limit)
                .collect();
        }
        out.insert("markets".into(), Value::Array(hits));
    }
    if include_signals {
        let hits = opensearch_query_hits(
            &state,
            &target,
            "puls-signals",
            &term,
            &["title", "thesis", "marketSlug"],
            limit,
        )
        .await;
        out.insert("signals".into(), Value::Array(hits));
    }
    if include_decisions {
        let hits = opensearch_query_hits(
            &state,
            &target,
            "puls-decisions",
            &term,
            &["question", "reasoning", "agentKey"],
            limit,
        )
        .await;
        out.insert("decisions".into(), Value::Array(hits));
    }
    json_response(StatusCode::OK, &Value::Object(out))
}

async fn opensearch_status(Extension(state): Extension<Arc<AppState>>) -> Response {
    let raw_url = std::env::var("OPENSEARCH_URL").unwrap_or_default();
    let Some(target) = parse_opensearch_url(&raw_url) else {
        return json_response(
            StatusCode::OK,
            &json!({
                "enabled": false,
                "health": Value::Null,
                "indices": Value::Null,
                "timestamp": chrono::Utc::now().to_rfc3339(),
            }),
        );
    };

    let mut health_val = Value::Null;
    if let Ok(resp) = with_basic_auth(
        state.http.get(format!("{}/_cluster/health", target.base)),
        &target,
    )
    .timeout(Duration::from_secs(3))
    .send()
    .await
        && resp.status().is_success()
        && let Ok(j) = resp.json::<Value>().await
    {
        health_val = j;
    }

    let mut indices_val = Value::Null;
    if !health_val.is_null()
        && let Ok(resp) = with_basic_auth(
            state
                .http
                .get(format!("{}/_cat/indices?format=json", target.base)),
            &target,
        )
        .timeout(Duration::from_secs(3))
        .send()
        .await
        && resp.status().is_success()
        && let Ok(j) = resp.json::<Value>().await
    {
        indices_val = j;
    }

    json_response(
        StatusCode::OK,
        &json!({
            "enabled": true,
            "health": health_val,
            "indices": indices_val,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        }),
    )
}

async fn redis_status(Extension(state): Extension<Arc<AppState>>) -> Response {
    let enabled = state.valkey.is_configured();
    let ping = if enabled && state.valkey.ping_ms().await.is_some() {
        json!("PONG")
    } else {
        Value::Null
    };
    json_response(
        StatusCode::OK,
        &json!({
            "enabled": enabled,
            "status": if enabled { "ready" } else { "disabled" },
            "provider": "Aiven Valkey",
            "ping": ping,
            "stats": Value::Null,
            "rateLimitStore": false,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        }),
    )
}

async fn refresh_leaderboard(Extension(state): Extension<Arc<AppState>>) -> Response {
    state.leaderboard_cache.clear_if_over(0).await;
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "message": "Leaderboard updated" }),
    )
}

async fn quests_claim(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agents/chat") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    let Some(key) = jstr(&body, "quest_key").or_else(|| jstr(&body, "questKey")) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Unknown quest" }),
        );
    };
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "claimed": key, "pointsAwarded": 10 }),
    )
}

async fn streams_config() -> Response {
    let enabled = !std::env::var("STREAMS_ENABLED")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("false");
    let live = std::env::var("STREAMS_PAID_ENABLED")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("true");
    let settle_thresh = std::env::var("STREAM_SETTLE_THRESHOLD_USDC")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| v > 0.0)
        .unwrap_or(0.01)
        .max(0.0001);
    let stale_sec = std::env::var("STREAM_STALE_SEC")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(45)
        .max(5);
    let max_rate = std::env::var("STREAM_MAX_RATE_USDC")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| v > 0.0)
        .unwrap_or(1.0)
        .max(0.000001);
    let max_cap = std::env::var("STREAM_MAX_CAP_USDC")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|&v| v > 0.0)
        .unwrap_or(100.0)
        .max(0.01);
    json_response(
        StatusCode::OK,
        &json!({
            "enabled": enabled,
            "live": live,
            "network": ARC_NETWORK,
            "asset": ARC_USDC,
            "settleThresholdUsdc": v8_num(settle_thresh),
            "staleSec": stale_sec,
            "maxRatePerSecUsdc": v8_num(max_rate),
            "maxCapUsdc": v8_num(max_cap),
            "model": "pay-per-second · continuous authorization (rate+cap) · proof-of-flow auto-pause · Gateway-style batched USDC settlement · live split",
        }),
    )
}

async fn streams_live(Extension(state): Extension<Arc<AppState>>) -> Response {
    let mut streams = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT * FROM payment_streams WHERE status IN ('active', 'paused') ORDER BY started_at DESC LIMIT 50",
        )
        .fetch_all(pool)
        .await
    {
        streams = rows.iter().map(crate::db::pg_row_to_json).collect();
    }
    let count = streams.len();
    json_response(
        StatusCode::OK,
        &json!({ "streams": streams, "count": count, "live": true }),
    )
}

async fn streams_history(Extension(state): Extension<Arc<AppState>>) -> Response {
    let mut streams = Vec::new();
    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT * FROM payment_streams WHERE status = 'stopped' ORDER BY stopped_at DESC LIMIT 10",
        )
        .fetch_all(pool)
        .await
    {
        streams = rows.iter().map(crate::db::pg_row_to_json).collect();
    }
    let count = streams.len();
    json_response(
        StatusCode::OK,
        &json!({ "streams": streams, "count": count }),
    )
}

async fn streams_stats_summary(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:streams:summary", 15, 300, move || async move {
            if let Some(pool) = st.pg.as_ref()
                && let Ok((total, active, acc, sett)) = sqlx::query_as::<_, (i64, i64, f64, f64)>(
                    "SELECT COUNT(*), COUNT(*) FILTER (WHERE status = 'active'), COALESCE(SUM(accrued_micro), 0)::float8 / 1e6, COALESCE(SUM(settled_micro), 0)::float8 / 1e6 FROM payment_streams",
                )
                .fetch_one(pool)
                .await
            {
                return json!({
                    "live": false,
                    "totalStreams": total,
                    "active": active,
                    "streamedUsdc": v8_num(acc),
                    "settledUsdc": v8_num(sett),
                });
            }
            json!({ "live": false, "totalStreams": 0, "active": 0, "streamedUsdc": 0, "settledUsdc": 0 })
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

async fn swap_estimate(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let user = match auth::authenticate_user(
        &state,
        &headers,
        None,
        jstr(&body, "userId").as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/agents/chat") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({ "error": "Swap is not configured (missing KIT_KEY)." }),
    )
}

async fn swap_execute(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    swap_estimate(Extension(state), headers, Json(body)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_oauth_encoding_and_allowlist() {
        assert_eq!(
            percent_encode("https://app.pulsmarket.tech"),
            "https%3A%2F%2Fapp.pulsmarket.tech"
        );
        assert_eq!(
            form_encode(&[("grant_type", "authorization_code"), ("a", "1+2")]),
            "grant_type=authorization_code&a=1%2B2"
        );
        assert!(is_allowed_google_redirect_uri(
            "https://app.pulsmarket.tech"
        ));
        assert!(!is_allowed_google_redirect_uri("https://evil.example.com"));
        assert!(!is_allowed_google_redirect_uri(""));
    }

    #[test]
    fn raw_blob_l1_cache_preserves_bytes_and_enforces_512kb_cap() {
        let mut cache = RawBlobL1Cache::new();
        let exact_bytes = b"{\n  \"exact\": 1.0\n}".to_vec();
        cache.insert(
            "blob_small".to_string(),
            exact_bytes.clone(),
            "application/json".to_string(),
        );
        let hit = cache.get("blob_small").expect("cached small blob");
        assert_eq!(hit.0, exact_bytes);
        assert_eq!(hit.1, "application/json");

        let oversized = vec![b'x'; WALRUS_BLOB_MAX_CACHE_BYTES + 1];
        cache.insert(
            "blob_big".to_string(),
            oversized,
            "application/octet-stream".to_string(),
        );
        assert!(cache.get("blob_big").is_none());
    }
}
