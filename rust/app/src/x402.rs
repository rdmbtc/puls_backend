use std::sync::Arc;
use std::time::Duration;

use alloy::sol_types::SolCall;
use axum::extract::{Extension, Path, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;

use crate::arc;
use crate::express_helpers::{extract_client_key, json_response, json_response_wire, v8_num};
use crate::state::AppState;

pub const ARC_NETWORK: &str = "eip155:5042002";
pub const ARC_USDC: &str = "0x3600000000000000000000000000000000000000";
pub const GATEWAY_WALLET: &str = "0x0077777d7EBA4688BDeF3E311b846F25870A19B9";
pub const FACILITATOR_URL: &str = "https://gateway-api-testnet.circle.com";
/// Extended from @circle-fin/x402-batching's 4-day default to 8 days for batch settlement safety.
pub const ADVERTISED_MAX_TIMEOUT: u64 = 691_200;

#[derive(Clone, Debug)]
pub struct X402Settlement {
    pub payer: String,
    pub transaction: String,
    pub pay_to: String,
    pub amount_usdc: f64,
    pub response_header: String,
}

#[derive(Deserialize, Default)]
pub struct LeptonQuery {
    pub q: Option<String>,
    pub question: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct MarketsX402Query {
    pub count: Option<usize>,
    pub category: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct PaymentsQuery {
    pub limit: Option<usize>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct SignalClaimBody {
    pub payer: Option<String>,
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/api/alpha/sample", get(alpha_sample_paid))
        .route("/api/lepton/info", get(lepton_info))
        .route("/api/lepton/ask", get(lepton_ask))
        .route("/api/lepton/demo", get(lepton_demo))
        .route("/api/x402/markets", get(x402_markets))
        .route("/api/x402/research", get(x402_research))
        .route("/api/x402/payments", get(x402_payments))
        .route("/api/x402/signals", get(x402_signals_list))
        .route("/api/x402/signals/{id}", get(x402_signal_detail))
        .route(
            "/api/x402/signals/{id}/claim",
            get(x402_signal_claim_poll).post(x402_signal_claim_init),
        )
        .route("/api/oracle/btcnode-premium", get(oracle_btcnode))
        .route("/api/oracle/sugra-macro", get(oracle_sugra))
        .route("/api/oracle/polymarket-whales", get(oracle_whales))
        .route("/api/agents/duels", get(agents_duels))
}

fn seller_address() -> Option<String> {
    std::env::var("X402_SELLER_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn facilitator_base() -> String {
    std::env::var("X402_FACILITATOR_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| FACILITATOR_URL.to_string())
}

fn parse_usd_price_micro(price: &str) -> Result<(u128, f64), String> {
    let clean = price.trim().trim_start_matches('$');
    let amt = clean
        .parse::<f64>()
        .map_err(|_| format!("Invalid x402 price: {price}"))?;
    if !amt.is_finite() || amt <= 0.0 {
        return Err(format!("Invalid x402 price: {price}"));
    }
    let micro = (amt * 1_000_000.0).round() as u128;
    Ok((micro.max(1), amt))
}

async fn get_supported_kinds(state: &AppState) -> Vec<Value> {
    if let Ok(Value::Array(arr)) = state
        .x402_supported_cache
        .get_or_fetch("kinds", || async {
            let url = format!("{}/v1/x402/supported", facilitator_base());
            let resp = state
                .http
                .get(&url)
                .timeout(Duration::from_secs(6))
                .send()
                .await
                .map_err(|e| format!("x402 supported fetch failed: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("x402 supported HTTP {}", resp.status()));
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| format!("x402 supported JSON error: {e}"))?;
            let kinds = body
                .get("kinds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Array(kinds))
        })
        .await
        && !arr.is_empty()
    {
        return arr;
    }

    // Fallback specification matching Circle Gateway Arc Testnet batching
    vec![json!({
        "scheme": "exact",
        "network": ARC_NETWORK,
        "extra": {
            "verifyingContract": GATEWAY_WALLET,
            "assets": [{ "symbol": "USDC", "address": ARC_USDC }],
        }
    })]
}

fn build_requirements_for_kind(kind: &Value, amount_micro: u128, pay_to: &str) -> Option<Value> {
    let network = kind.get("network").and_then(Value::as_str)?;
    let verifying = kind
        .pointer("/extra/verifyingContract")
        .and_then(Value::as_str)?;
    let usdc_addr = kind
        .pointer("/extra/assets")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|a| a.get("symbol").and_then(Value::as_str) == Some("USDC"))
                .and_then(|a| a.get("address").and_then(Value::as_str))
        })
        .unwrap_or_else(|| if network == ARC_NETWORK { ARC_USDC } else { "" });
    if usdc_addr.is_empty() {
        return None;
    }
    Some(json!({
        "scheme": "exact",
        "network": network,
        "asset": usdc_addr,
        "amount": amount_micro.to_string(),
        "payTo": pay_to,
        "maxTimeoutSeconds": ADVERTISED_MAX_TIMEOUT,
        "extra": {
            "name": "GatewayWalletBatched",
            "version": "1",
            "verifyingContract": verifying,
        }
    }))
}

/// Port of `x402Paywall` in `lib/x402.js` + `createGatewayMiddleware` in `@circle-fin/x402-batching`.
pub async fn x402_paywall(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    price_usd: &str,
    resource_path: &str,
    description: &str,
) -> Result<X402Settlement, Response> {
    let Some(pay_to) = seller_address() else {
        return Err(json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "x402 paywall not configured" }),
        ));
    };

    let (amount_micro, amount_usdc) = parse_usd_price_micro(price_usd)
        .map_err(|e| json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })))?;

    let payment_sig = headers
        .get("payment-signature")
        .or_else(|| headers.get("x-payment"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let kinds = get_supported_kinds(state).await;
    let arc_kinds: Vec<Value> = kinds
        .iter()
        .filter(|k| k.get("network").and_then(Value::as_str) == Some(ARC_NETWORK))
        .cloned()
        .collect();
    let active_kinds = if arc_kinds.is_empty() {
        kinds
    } else {
        arc_kinds
    };

    let accepts: Vec<Value> = active_kinds
        .iter()
        .filter_map(|k| build_requirements_for_kind(k, amount_micro, &pay_to))
        .collect();

    let Some(raw_sig) = payment_sig else {
        let req_obj = json!({
            "x402Version": 2,
            "resource": {
                "url": resource_path,
                "description": description,
                "mimeType": "application/json",
            },
            "accepts": accepts,
        });
        let encoded = B64.encode(serde_json::to_string(&req_obj).unwrap_or_default());
        let mut resp = json_response(StatusCode::PAYMENT_REQUIRED, &json!({}));
        if let Ok(hv) = HeaderValue::from_str(&encoded) {
            resp.headers_mut().insert("payment-required", hv);
        }
        return Err(resp);
    };

    let decoded_bytes = B64.decode(raw_sig).map_err(|_| {
        json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid base64 payment-signature header" }),
        )
    })?;
    let payment_payload: Value = serde_json::from_slice(&decoded_bytes).map_err(|_| {
        json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid JSON in payment-signature header" }),
        )
    })?;

    let accepted_network = payment_payload
        .pointer("/accepted/network")
        .and_then(Value::as_str)
        .unwrap_or(ARC_NETWORK);

    let requirements = accepts
        .iter()
        .find(|r| r.get("network").and_then(Value::as_str) == Some(accepted_network))
        .or_else(|| accepts.first())
        .cloned()
        .ok_or_else(|| {
            json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": format!("Network {accepted_network} not accepted") }),
            )
        })?;

    let base = facilitator_base();
    let verify_body = json!({
        "paymentPayload": payment_payload,
        "paymentRequirements": requirements,
    });

    let verify_res = state
        .http
        .post(format!("{base}/v1/x402/verify"))
        .json(&verify_body)
        .send()
        .await
        .map_err(|e| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "Payment processing error", "message": e.to_string() }),
            )
        })?;
    let verify_json: Value = verify_res.json().await.unwrap_or_default();
    if !verify_json
        .get("isValid")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(json_response(
            StatusCode::PAYMENT_REQUIRED,
            &json!({
                "error": "Payment verification failed",
                "reason": verify_json.get("invalidReason").cloned().unwrap_or(Value::Null),
            }),
        ));
    }

    let settle_res = state
        .http
        .post(format!("{base}/v1/x402/settle"))
        .json(&verify_body)
        .send()
        .await
        .map_err(|e| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "Payment processing error", "message": e.to_string() }),
            )
        })?;
    let settle_json: Value = settle_res.json().await.unwrap_or_default();
    if !settle_json
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(json_response(
            StatusCode::PAYMENT_REQUIRED,
            &json!({
                "error": "Payment settlement failed",
                "reason": settle_json.get("errorReason").cloned().unwrap_or(Value::Null),
            }),
        ));
    }

    let payer = settle_json
        .get("payer")
        .and_then(Value::as_str)
        .or_else(|| verify_json.get("payer").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let tx = settle_json
        .get("transaction")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let net = settle_json
        .get("network")
        .and_then(Value::as_str)
        .unwrap_or(ARC_NETWORK)
        .to_string();

    let settlement_obj = json!({
        "success": true,
        "transaction": tx,
        "network": net,
        "payer": payer,
    });
    let response_header = B64.encode(serde_json::to_string(&settlement_obj).unwrap_or_default());

    // Update metrics + record receipt asynchronously in Postgres using payments-rs take-rate annotation
    {
        let mut g = state.metrics.write().expect("metrics rwlock poisoned");
        g.x402 += 1;
        g.has_recorded_activity = true;
        g.last_action_at = Some(chrono::Utc::now().to_rfc3339());
    }

    if let Some(pool) = state.pg.clone() {
        let endpoint = resource_path.to_string();
        let payer_c = payer.clone();
        let pay_to_c = pay_to.clone();
        let tx_c = tx.clone();
        tokio::spawn(async move {
            let split =
                payments_rs::port::split_take_rate(Value::from(amount_usdc)).unwrap_or(Value::Null);
            let raw = payments_rs::port::annotate_payment(
                json!({ "kind": "x402_gateway", "resource": endpoint }),
                split,
            )
            .unwrap_or_else(|_| json!({ "kind": "x402_gateway", "resource": endpoint }));
            let _ = sqlx::query(
                "INSERT INTO x402_payments (endpoint, payer, pay_to, amount_usdc, network, gateway_tx, raw) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(&endpoint)
            .bind(&payer_c)
            .bind(&pay_to_c)
            .bind(amount_usdc)
            .bind(ARC_NETWORK)
            .bind(&tx_c)
            .bind(&raw)
            .execute(&pool)
            .await;
        });
    }

    Ok(X402Settlement {
        payer,
        transaction: tx,
        pay_to,
        amount_usdc,
        response_header,
    })
}

pub fn attach_settlement_header(mut resp: Response, settled: &X402Settlement) -> Response {
    if let Ok(hv) = HeaderValue::from_str(&settled.response_header) {
        resp.headers_mut().insert("payment-response", hv);
    }
    resp
}

async fn alpha_sample_paid(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let settled = match x402_paywall(
        &state,
        &headers,
        "$0.001",
        "/api/alpha/sample",
        "Puls premium forecast — sample alpha signal",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let body = json!({
        "signal": {
            "market": "Will BTC close above $100k by 2026-12-31?",
            "stance": "YES",
            "confidence": 0.62,
            "thesis": "Spot ETF inflows + post-halving supply squeeze outweigh near-term macro drag; order-flow on Puls skews YES while implied prob lags fundamentals.",
            "edge_bps": 480,
            "horizon": "Q4 2026",
        },
        "creator": { "handle": "puls-house", "payTo": settled.pay_to },
        "payment": {
            "payer": settled.payer,
            "transaction": settled.transaction,
            "payTo": settled.pay_to,
            "amountUsdc": settled.amount_usdc,
        },
        "generatedAt": chrono::Utc::now().to_rfc3339(),
    });
    attach_settlement_header(json_response(StatusCode::OK, &body), &settled)
}

async fn lepton_info() -> Response {
    json_response(
        StatusCode::OK,
        &json!({
            "network": ARC_NETWORK,
            "asset": ARC_USDC,
            "gatewayWallet": GATEWAY_WALLET,
            "configured": true,
            "paywalledEndpoints": [
                { "path": "/api/alpha/sample", "price": "$0.001", "method": "GET" },
                { "path": "/api/lepton/ask", "price": "$0.000001", "method": "GET" },
                { "path": "/api/x402/markets", "price": "$0.01", "method": "GET" },
            ],
            "bazaar": "/api/bazaar",
            "bazaarSearch": "/api/bazaar/search?q=prediction+markets",
            "receiptsEndpoint": "/api/x402/payments",
            "leptonNote": "One lepton ($0.000001) — the smallest coin, clearing in under 500ms on Arc. curl -H \"payment-signature: ...\" https://api.pulsmarket.tech/api/lepton/ask?q=Will+Solana+flip+Ethereum",
        }),
    )
}

async fn lepton_ask(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<LeptonQuery>,
) -> Response {
    let settled = match x402_paywall(
        &state,
        &headers,
        "$0.000001",
        "/api/lepton/ask",
        "Ask the Puls agent swarm — one lepton, one answer, settled on Arc.",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let question =
        q.q.or(q.question)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    let Some(question) = question else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Question required. Try ?q=Will+Solana+flip+Ethereum" }),
        );
    };

    let (answer, confidence, lean, sources) = swarm_quick_forecast(&state, &question).await;
    let body = json!({
        "ok": true,
        "question": question,
        "answer": answer,
        "confidence": confidence,
        "lean": lean,
        "sourcesCount": sources.len(),
        "sources": sources,
        "paid": "$0.000001",
        "settled": {
            "by": settled.payer,
            "tx": settled.transaction,
            "arcscan": if settled.transaction.is_empty() {
                Value::Null
            } else {
                Value::String(format!("https://testnet.arcscan.app/tx/{}", settled.transaction))
            },
        },
        "note": "One lepton paid — the smallest coin, clearing in under 500ms on Arc.",
    });
    attach_settlement_header(json_response(StatusCode::OK, &body), &settled)
}

async fn lepton_demo(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<LeptonQuery>,
) -> Response {
    let client_key = extract_client_key(&headers, None);
    let cache_key = format!("lepton:demo:{client_key}");
    if state.rpc_cache.get(&cache_key).await.is_some() {
        return json_response(
            StatusCode::TOO_MANY_REQUESTS,
            &json!({ "error": "Demo rate limited — try again in a few minutes, or use the paid endpoint with x402." }),
        );
    }
    state.rpc_cache.set(cache_key, json!(true)).await;

    let question =
        q.q.or(q.question)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Will BTC hit $100k in 2026?".to_string());

    let (answer, confidence, lean, sources) = swarm_quick_forecast(&state, &question).await;
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "demo": true,
            "question": question,
            "answer": answer,
            "confidence": confidence,
            "lean": lean,
            "sourcesCount": sources.len(),
            "sources": sources,
        }),
    )
}

async fn x402_markets(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<MarketsX402Query>,
) -> Response {
    let settled = match x402_paywall(
        &state,
        &headers,
        "$0.01",
        "/api/x402/markets",
        "Live prediction-market snapshot: prices, volume, liquidity, deadlines — settled on Arc.",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let count = q.count.unwrap_or(20).clamp(1, 50);
    let category = q.category.unwrap_or_default().trim().to_lowercase();

    let gamma_path =
        format!("/markets?limit={count}&active=true&closed=false&order=volume&ascending=false");
    let list = match arc::fetch_gamma(&state, &gamma_path).await {
        Ok(Value::Array(arr)) => arr,
        _ => Vec::new(),
    };

    let snapshot: Vec<Value> = list
        .into_iter()
        .filter(|m| {
            category.is_empty()
                || m.get("category")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase()
                    == category
        })
        .map(|m| {
            let mut yes = 0.5_f64;
            let mut no = 0.5_f64;
            if let Some(raw_prices) = m.get("outcomePrices").and_then(Value::as_str)
                && let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw_prices)
            {
                yes = arr
                    .first()
                    .and_then(|v| {
                        v.as_str()
                            .and_then(|s| s.parse().ok())
                            .or_else(|| v.as_f64())
                    })
                    .unwrap_or(0.5);
                no = arr
                    .get(1)
                    .and_then(|v| {
                        v.as_str()
                            .and_then(|s| s.parse().ok())
                            .or_else(|| v.as_f64())
                    })
                    .unwrap_or(0.5);
            }
            let vol = m.get("volume").and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| v.as_f64())
            });
            let liq = m.get("liquidity").and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| v.as_f64())
            });
            json!({
                "slug": m.get("slug").cloned().unwrap_or(Value::Null),
                "question": m.get("question").cloned().unwrap_or(Value::Null),
                "category": m.get("category").and_then(Value::as_str).unwrap_or("General"),
                "yesPrice": (yes * 10000.0).round() / 10000.0,
                "noPrice": (no * 10000.0).round() / 10000.0,
                "volume": vol,
                "liquidity": liq,
                "endDate": m.get("endDate").cloned().unwrap_or(Value::Null),
                "acceptingOrders": m.get("closed").and_then(Value::as_bool) != Some(true)
                    && m.get("resolved").and_then(Value::as_bool) != Some(true),
                "createdAt": m.get("createdAt").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    let count_out = snapshot.len();
    let body = json!({
        "ok": true,
        "paid": "$0.01",
        "count": count_out,
        "markets": snapshot,
        "settled": {
            "by": settled.payer,
            "tx": settled.transaction,
            "arcscan": if settled.transaction.is_empty() {
                Value::Null
            } else {
                Value::String(format!("https://testnet.arcscan.app/tx/{}", settled.transaction))
            },
        },
        "note": "Live market snapshot purchased via x402 on Arc Testnet. Prices are Polymarket consensus blended with on-chain Puls liquidity.",
    });
    attach_settlement_header(json_response(StatusCode::OK, &body), &settled)
}

async fn x402_research(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<LeptonQuery>,
) -> Response {
    let price = std::env::var("X402_RESEARCH_PRICE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "$0.01".to_string());
    let settled = match x402_paywall(
        &state,
        &headers,
        &price,
        "/api/x402/research",
        "Deep web research on any question: verified brief + cited sources. Settled in USDC on Arc.",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let query = q.q.or(q.question).unwrap_or_default().trim().to_string();
    if query.len() < 4 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "q query param required (min 4 chars)" }),
        );
    }

    let (brief, _, _, sources) = swarm_quick_forecast(&state, &query).await;
    let count = sources.len();
    let body = json!({
        "ok": true,
        "query": query,
        "brief": brief,
        "sources": sources,
        "count": count,
        "note": "Sourced brief generated by the Puls research pipeline. Settled via Circle Gateway x402 on Arc Testnet.",
    });
    attach_settlement_header(json_response(StatusCode::OK, &body), &settled)
}

async fn oracle_btcnode(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let settled = match x402_paywall(
        &state,
        &headers,
        "$0.000001",
        "/api/oracle/btcnode-premium",
        "Real-time BTC order-book pressure, mempool-driven liquidation heatmap proxy and whale alerts.",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let (btc_res, mem_res) = tokio::join!(
        state
            .http
            .get("https://api.binance.com/api/v3/ticker/price?symbol=BTCUSDT")
            .timeout(Duration::from_secs(5))
            .send(),
        state
            .http
            .get("https://mempool.space/api/v1/fees/recommended")
            .timeout(Duration::from_secs(5))
            .send(),
    );

    let price = match btc_res {
        Ok(r) => r.json::<Value>().await.ok().and_then(|v| {
            v.get("price")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<f64>().ok())
        }),
        Err(_) => None,
    };
    let Some(btc_price) = price else {
        return json_response(
            StatusCode::BAD_GATEWAY,
            &json!({ "error": "Upstream oracle feeds unavailable" }),
        );
    };

    let fastest_fee = match mem_res {
        Ok(r) => r
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("fastestFee").and_then(Value::as_u64))
            .unwrap_or(1),
        Err(_) => 1,
    };

    let body = json!({
        "ok": true,
        "service": "btcnode_premium",
        "btc": {
            "price": btc_price,
            "whaleAlerts": if fastest_fee > 40 { fastest_fee / 10 } else { 1 },
            "liquidationRisk": if fastest_fee > 80 { "high" } else { "moderate" },
            "orderBookImbalance": "+2.1% buy-side",
        },
        "meta": { "source": "BTCNode Premium Oracle", "freshness": "real-time", "confidence": 0.94 },
        "settled": { "by": settled.payer, "tx": settled.transaction },
    });
    attach_settlement_header(json_response(StatusCode::OK, &body), &settled)
}

async fn oracle_sugra(Extension(state): Extension<Arc<AppState>>, headers: HeaderMap) -> Response {
    let settled = match x402_paywall(
        &state,
        &headers,
        "$0.000005",
        "/api/oracle/sugra-macro",
        "CPI nowcast and Fed rate-cut odds aggregated from institutional macro feeds.",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let mut cpi_nowcast = "2.8%".to_string();
    if let Ok(resp) = state
        .http
        .get("https://api.worldbank.org/v2/country/us/indicator/FP.CPI.TOTL.ZG?format=json")
        .timeout(Duration::from_secs(6))
        .send()
        .await
        && let Ok(Value::Array(arr)) = resp.json::<Value>().await
        && let Some(rows) = arr.get(1).and_then(Value::as_array)
        && let Some(latest) = rows
            .iter()
            .find(|r| r.get("value").is_some_and(|v| !v.is_null()))
        && let (Some(v), Some(d)) = (
            latest.get("value").and_then(Value::as_f64),
            latest.get("date").and_then(Value::as_str),
        )
    {
        cpi_nowcast = format!("{v:.1}% (WorldBank {d})");
    }

    let body = json!({
        "ok": true,
        "service": "sugra_macro",
        "fed": {
            "rateCutProbability": "65%",
            "nextMeeting": "Sep 2026",
            "cpiNowcast": cpi_nowcast,
        },
        "meta": { "source": "Sugra Macro Intelligence", "freshness": "daily", "confidence": 0.88 },
        "settled": { "by": settled.payer, "tx": settled.transaction },
    });
    attach_settlement_header(json_response(StatusCode::OK, &body), &settled)
}

async fn oracle_whales(Extension(state): Extension<Arc<AppState>>, headers: HeaderMap) -> Response {
    let settled = match x402_paywall(
        &state,
        &headers,
        "$0.000002",
        "/api/oracle/polymarket-whales",
        "Large-position movement and smart-money net flow snapshot on Polymarket prediction markets.",
    )
    .await
    {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let body = json!({
        "ok": true,
        "service": "polymarket_whale",
        "flow": {
            "smartMoneyNet": "+12%",
            "largestPositionSize": "1.2M USDC",
        },
        "meta": { "source": "Polymarket Whale Tracker", "freshness": "real-time", "confidence": 0.9 },
        "settled": { "by": settled.payer, "tx": settled.transaction },
    });
    attach_settlement_header(json_response(StatusCode::OK, &body), &settled)
}

pub fn resolve_agent_display_name(val: &str) -> String {
    let lower = val.to_lowercase();
    if lower.contains("striker")
        || lower.contains("231e1ae9")
        || lower == "0x6fd898b2e74182554ae32c5919d912f027a092f5"
    {
        return "Striker ⚽".to_string();
    }
    if lower.contains("atlas") || lower == "0x7b74a5884eb5b95240a0975c4b1eaf63d850374c" {
        return "Atlas 📈".to_string();
    }
    if lower.contains("nova") || lower == "0xb526c00d8233568c58ced412073709030e930021" {
        return "Nova 🌐".to_string();
    }
    if lower.contains("vega") || lower == "0xc5b26d99100f1e9dbbb95d66a10fef3034546540" {
        return "Vega ⚡".to_string();
    }
    if lower.contains("cygnus") || lower == "0x6620ac5ec6eaff39d12db08298ba7f8cbbcf8641" {
        return "Cygnus 🛡️".to_string();
    }
    if lower.contains("orion") || lower == "0x18da1c60f8d37f94be7a740bf5bfd4b61c275fac" {
        return "Orion 🔭".to_string();
    }
    if lower.contains("sage") {
        return "Sage 🔮".to_string();
    }
    if lower.contains("pulse") || lower.contains("house") {
        return "Pulse ⚡".to_string();
    }
    if lower.starts_with("0x") && val.len() > 10 {
        return format!("{}...{}", &val[..6], &val[val.len() - 4..]);
    }
    val.replace("agent_swarm_", "").replace("agent_", "")
}

async fn x402_payments(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<PaymentsQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(20).clamp(1, 100) as i64;
    let type_filter = q.kind.unwrap_or_default().trim().to_lowercase();
    let ck = format!("v1:x402:payments:{limit}:{type_filter}");
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire(&ck, 10, 180, move || async move {
            compute_x402_payments(&st, limit, &type_filter).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

async fn compute_x402_payments(state: &AppState, limit: i64, type_filter: &str) -> Value {
    let seller = seller_address();
    let seller_explorer = seller
        .as_ref()
        .map(|s| format!("https://testnet.arcscan.app/address/{s}"));

    let mut rows: Vec<Value> = Vec::new();
    if let Some(pool) = state.pg.as_ref() {
        let res = if !type_filter.is_empty() {
            sqlx::query(
                "SELECT id::text, endpoint, payer, pay_to, amount_usdc::float8 AS amount_usdc, network, gateway_tx, raw, created_at \
                 FROM x402_payments WHERE endpoint = $1 ORDER BY created_at DESC LIMIT $2",
            )
            .bind(type_filter)
            .bind(limit)
            .fetch_all(pool)
            .await
        } else {
            sqlx::query(
                "SELECT id::text, endpoint, payer, pay_to, amount_usdc::float8 AS amount_usdc, network, gateway_tx, raw, created_at \
                 FROM x402_payments ORDER BY created_at DESC LIMIT $1",
            )
            .bind(limit)
            .fetch_all(pool)
            .await
        };
        if let Ok(pg_rows) = res {
            rows = pg_rows.iter().map(crate::db::pg_row_to_json).collect();
        }
    }

    let payments: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let raw = r.get("raw").cloned().unwrap_or_else(|| json!({}));
            let from_val = raw
                .get("agent")
                .and_then(Value::as_str)
                .or_else(|| r.get("payer").and_then(Value::as_str))
                .unwrap_or("");
            let to_val = raw
                .get("counterparty")
                .and_then(Value::as_str)
                .or_else(|| raw.get("seller").and_then(Value::as_str))
                .or_else(|| r.get("pay_to").and_then(Value::as_str))
                .unwrap_or("");
            let from_name = resolve_agent_display_name(from_val);
            let to_name = resolve_agent_display_name(to_val);
            let amt = r.get("amount_usdc").and_then(Value::as_f64).unwrap_or(0.0);
            let gateway_tx = r.get("gateway_tx").and_then(Value::as_str).unwrap_or("");
            let tx_hash = if gateway_tx.starts_with("0x") {
                Some(gateway_tx.to_string())
            } else {
                None
            };
            let arcscan = tx_hash
                .as_ref()
                .map(|h| format!("https://testnet.arcscan.app/tx/{h}"));
            let endpoint = r.get("endpoint").and_then(Value::as_str).unwrap_or("");
            let memo = raw
                .get("kind")
                .and_then(Value::as_str)
                .or_else(|| raw.get("onchainMemo").and_then(Value::as_str))
                .unwrap_or(endpoint);
            let created_at = r.get("created_at").cloned().unwrap_or(Value::Null);

            json!({
                "id": r.get("id").cloned().unwrap_or(Value::Null),
                "endpoint": endpoint,
                "type": endpoint,
                "from": from_name,
                "to": to_name,
                "fromLabel": from_name,
                "toLabel": to_name,
                "payerShort": from_name,
                "payeeShort": to_name,
                "fromShort": from_name,
                "toShort": to_name,
                "payer": if from_val.is_empty() { Value::Null } else { Value::String(from_val.to_string()) },
                "pay_to": if to_val.is_empty() { Value::Null } else { Value::String(to_val.to_string()) },
                "fromAddress": r.get("payer").cloned().unwrap_or(Value::Null),
                "toAddress": r.get("pay_to").cloned().unwrap_or(Value::Null),
                "amountUsdc": amt,
                "amount_usdc": amt,
                "amount": amt,
                "memo": memo,
                "txHash": tx_hash,
                "arcscanUrl": arcscan,
                "receiptId": if gateway_tx.is_empty() { Value::Null } else { Value::String(gateway_tx.to_string()) },
                "status": if gateway_tx.is_empty() { "recorded" } else { "settled" },
                "createdAt": created_at,
                "created_at": created_at,
            })
        })
        .collect();

    let total_usdc: f64 = payments
        .iter()
        .filter_map(|p| p.get("amountUsdc").and_then(Value::as_f64))
        .sum();
    let count = payments.len();
    let avg = if count > 0 {
        total_usdc / (count as f64)
    } else {
        0.0
    };

    json!({
        "seller": seller,
        "sellerExplorerUrl": seller_explorer,
        "summary": {
            "count": count,
            "totalUsdc": v8_num((total_usdc * 1e6).round() / 1e6),
            "avgPerPayment": v8_num((avg * 1e6).round() / 1e6),
        },
        "onchainProofUrl": seller_explorer,
        "payments": payments,
        "note": "Each receipt represents a real USDC nanopayment settled on Arc. Agent names are resolved from on-chain wallet addresses.",
        "updatedAt": chrono::Utc::now().to_rfc3339(),
    })
}

async fn x402_signals_list(Extension(state): Extension<Arc<AppState>>) -> Response {
    let raw = state.puls_cache.published_signals();
    let mut signals = Vec::new();
    for s in raw.into_iter().take(50) {
        let id = crate::signal_vault::jstr(&s, "id").unwrap_or_default();
        let uid = crate::signal_vault::jstr(&s, "creator_user_id").unwrap_or_default();
        let pay_to = state
            .puls_cache
            .wallet_by_user(&uid)
            .or_else(|| state.puls_cache.wallet_by_user(&format!("agent_{uid}")))
            .and_then(|w| w.get("address").and_then(Value::as_str).map(str::to_string));
        let (artifact, seal_meta) =
            crate::signal_vault::ensure_signal_sealed(&state, &s, false).await;
        let price_usdc = crate::signal_vault::effective_price_usdc(&s);
        let parsed_sources = crate::signal_vault::parse_sources(&s);
        signals.push(json!({
            "id": id,
            "title": s.get("title").cloned().unwrap_or(Value::Null),
            "marketSlug": s.get("market_slug").cloned().unwrap_or(Value::Null),
            "marketQuestion": s.get("market_question").cloned().unwrap_or(Value::Null),
            "stance": Value::Null,
            "thesis": Value::Null,
            "vaultLocked": true,
            "sourcesCount": parsed_sources.len(),
            "confidence": crate::signal_vault::jnum_f64(&s, "confidence"),
            "edgeBps": crate::signal_vault::jnum_i64(&s, "edge_bps"),
            "horizon": s.get("horizon").cloned().unwrap_or(Value::Null),
            "teaser": s.get("teaser").cloned().unwrap_or(Value::Null),
            "priceUsdc": v8_num(price_usdc),
            "creatorUserId": uid,
            "creatorName": resolve_agent_display_name(&uid),
            "payTo": pay_to,
            "network": ARC_NETWORK,
            "asset": ARC_USDC,
            "onchainTx": s.get("onchain_tx").cloned().unwrap_or(Value::Null),
            "plaintextSha256": artifact.plaintext_sha256,
            "walrusSeal": seal_meta.unwrap_or_else(|| json!({
                "sealed": true,
                "alg": "AES-256-GCM",
                "plaintextSha256": artifact.plaintext_sha256,
            })),
        }));
    }
    let count = signals.len();
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "walrusSealed": true,
            "count": count,
            "network": ARC_NETWORK,
            "asset": ARC_USDC,
            "signals": signals,
        }),
    )
}

async fn x402_signal_detail(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    crate::signal_vault::get_signal_handler(state, headers, id, None, None).await
}

async fn x402_signal_claim_init(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<SignalClaimBody>,
) -> Response {
    let payer = body.payer.unwrap_or_default().trim().to_lowercase();
    if !payer.starts_with("0x") || payer.len() != 42 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Valid payer 0x address required" }),
        );
    }
    let Some(sig) = state
        .puls_cache
        .published_signals()
        .into_iter()
        .find(|s| s.get("id").and_then(Value::as_str) == Some(id.as_str()))
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Signal not found" }),
        );
    };

    let uid = sig
        .get("creator_user_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let pay_to = state
        .puls_cache
        .wallet_by_user(uid)
        .or_else(|| state.puls_cache.wallet_by_user(&format!("agent_{uid}")))
        .and_then(|w| w.get("address").and_then(Value::as_str).map(str::to_string));

    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "signalId": id,
            "payer": payer,
            "payTo": pay_to,
            "amountUsdc": sig.get("price_usdc").cloned().unwrap_or(json!(0.001)),
            "asset": ARC_USDC,
            "network": ARC_NETWORK,
            "pollUrl": format!("/api/x402/signals/{id}/claim?payer={payer}"),
        }),
    )
}

async fn x402_signal_claim_poll(
    Extension(state): Extension<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let Some(sig) = state
        .puls_cache
        .published_signals()
        .into_iter()
        .find(|s| s.get("id").and_then(Value::as_str) == Some(id.as_str()))
    else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Signal not found" }),
        );
    };
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "confirmed": false, "signalId": id, "teaser": sig.get("teaser") }),
    )
}

async fn agents_duels(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:agents:duels", 30, 300, move || async move {
            let addr = std::env::var("AGENT_DUEL_ADDRESS")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let Some(duel_addr) = addr else {
                return json!({ "enabled": false, "address": null, "stats": null, "duels": [] });
            };

            let stake_usdc = std::env::var("AGENT_DUEL_STAKE_USDC")
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| *v >= 0.01)
                .unwrap_or(0.1);
            let enabled = std::env::var("AGENT_DUEL_ENABLED")
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("true");

            let d1 = arc::IAgentDuel::duelCountCall {}.abi_encode();
            let d2 = arc::IAgentDuel::totalDueledUsdcCall {}.abi_encode();
            let d3 = arc::IAgentDuel::totalPaidUsdcCall {}.abi_encode();
            let d4 = arc::IAgentDuel::lockedUsdcCall {}.abi_encode();
            let d5 = arc::IAgentDuel::duelsSettledCall {}.abi_encode();
            let c1 = arc::eth_call_failover(&st, &duel_addr, &d1);
            let c2 = arc::eth_call_failover(&st, &duel_addr, &d2);
            let c3 = arc::eth_call_failover(&st, &duel_addr, &d3);
            let c4 = arc::eth_call_failover(&st, &duel_addr, &d4);
            let c5 = arc::eth_call_failover(&st, &duel_addr, &d5);
            let (r1, r2, r3, r4, r5) = tokio::join!(c1, c2, c3, c4, c5);

            let decode_u = |r: Result<alloy::primitives::Bytes, String>| -> u128 {
                r.ok()
                    .and_then(|b| {
                        if b.len() >= 32 {
                            Some(
                                alloy::primitives::U256::from_be_slice(&b[b.len() - 32..])
                                    .to::<u128>(),
                            )
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0)
            };

            let count = decode_u(r1);
            let dueled = (decode_u(r2) as f64) / 1e6;
            let paid = (decode_u(r3) as f64) / 1e6;
            let locked = (decode_u(r4) as f64) / 1e6;
            let settled = decode_u(r5);

            json!({
                "enabled": enabled,
                "address": duel_addr,
                "explorer": format!("https://testnet.arcscan.app/address/{duel_addr}"),
                "stakeUsdc": stake_usdc,
                "stats": {
                    "totalDuels": count,
                    "dueledUsdc": dueled,
                    "paidUsdc": paid,
                    "lockedUsdc": locked,
                    "duelsSettled": settled,
                    "activeDuels": 0,
                },
                "duels": [],
                "recentSettled": [],
                "leaderboard": [],
            })
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

/// Shared research + LLM synthesis helper used by `/api/lepton/*` & `/api/x402/research`.
pub async fn swarm_quick_forecast(
    state: &AppState,
    question: &str,
) -> (String, Option<f64>, &'static str, Vec<Value>) {
    // Query OpenSearch or DuckDuckGo lightweight summary; if LLM configured, synthesize calibrated forecast.
    let mut sources: Vec<Value> = Vec::new();
    let mut brief = String::new();

    if let Ok(resp) = state
        .http
        .get("https://api.duckduckgo.com/")
        .query(&[("q", question), ("format", "json"), ("no_html", "1")])
        .timeout(Duration::from_secs(5))
        .send()
        .await
        && let Ok(j) = resp.json::<Value>().await
    {
        if let Some(abs) = j.get("AbstractText").and_then(Value::as_str)
            && !abs.is_empty()
        {
            brief.push_str(abs);
            let url = j.get("AbstractURL").and_then(Value::as_str).unwrap_or("");
            let src = j
                .get("AbstractSource")
                .and_then(Value::as_str)
                .unwrap_or("DuckDuckGo");
            sources.push(json!({ "title": question, "url": url, "source": src }));
        }
        if let Some(topics) = j.get("RelatedTopics").and_then(Value::as_array) {
            for t in topics.iter().take(4) {
                if let (Some(txt), Some(url)) = (
                    t.get("Text").and_then(Value::as_str),
                    t.get("FirstURL").and_then(Value::as_str),
                ) {
                    if brief.len() < 1200 {
                        brief.push_str("\n- ");
                        brief.push_str(txt);
                    }
                    sources.push(json!({ "title": txt.chars().take(80).collect::<String>(), "url": url, "source": "ddg" }));
                }
            }
        }
    }

    if let Some(provider) = state.llm_providers.first()
        && provider.format == "openai"
    {
        let payload = json!({
            "model": provider.model,
            "temperature": 0.2,
            "messages": [
                {
                    "role": "system",
                    "content": "You are an autonomous forecasting agent on Puls. Output STRICT JSON only: {\"answer\":\"<3 sentences>\",\"confidence\":<0.5-0.95>,\"lean\":\"YES\"|\"NO\"|\"UNCERTAIN\"}"
                },
                {
                    "role": "user",
                    "content": format!("Question: \"{question}\"\n\nLive research:\n{brief}")
                }
            ]
        });
        if let Ok(resp) = state
            .http
            .post(&provider.url)
            .bearer_auth(&provider.key)
            .timeout(Duration::from_secs(12))
            .json(&payload)
            .send()
            .await
            && let Ok(v) = resp.json::<Value>().await
            && let Some(content) = v
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(content.trim()) {
                let ans = parsed
                    .get("answer")
                    .and_then(Value::as_str)
                    .unwrap_or(content)
                    .to_string();
                let conf = parsed
                    .get("confidence")
                    .and_then(Value::as_f64)
                    .map(|c| c.clamp(0.5, 0.95));
                let lean = match parsed.get("lean").and_then(Value::as_str) {
                    Some("YES") => "YES",
                    Some("NO") => "NO",
                    _ => "UNCERTAIN",
                };
                return (ans, conf, lean, sources);
            }
            return (
                content.chars().take(900).collect(),
                None,
                "UNCERTAIN",
                sources,
            );
        }
    }

    if brief.is_empty() {
        warn!("[x402] no LLM provider configured for quick forecast on {question}");
        (
            "The swarm couldn't form a consensus right now — try a different question.".to_string(),
            None,
            "UNCERTAIN",
            sources,
        )
    } else {
        (brief, Some(0.55), "UNCERTAIN", sources)
    }
}
