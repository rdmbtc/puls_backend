use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Extension, Path, Query};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::SecondsFormat;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::{self, AuthenticatedUser};
use crate::express_helpers::{
    RequestId, check_route_limiter, json_response, json_response_wire, json_response_with_cache,
    text_response, v8_num,
};
use crate::state::{AppState, epoch_ms};

const ARC_NETWORK: &str = "eip155:5042002";
const ARC_USDC: &str = "0x3600000000000000000000000000000000000000";
const ARC_GATEWAY_WALLET: &str = "0x0077777d7EBA4688BDeF3E311b846F25870A19B9";
const INDEXNOW_KEY: &str = "51e360e20e504c2ea2d600490b41c099";

#[derive(Deserialize, Default)]
pub struct AlphaListQuery {
    #[serde(rename = "userId")]
    pub user_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct QuoteBody {
    #[serde(rename = "fromChainId", alias = "sourceChainId")]
    pub from_chain_id: Option<String>,
    #[serde(rename = "amountUsdc", alias = "amount")]
    pub amount_usdc: Option<Value>,
    #[serde(rename = "destinationAddress")]
    pub destination_address: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct AuthRefreshBody {
    pub token: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct KeyGenerateBody {
    pub label: Option<String>,
    #[serde(rename = "userId")]
    pub user_id: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct KeyRevokeBody {
    pub id: Option<Value>,
    #[serde(rename = "userId")]
    pub user_id: Option<String>,
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/api/health", get(api_health))
        .route("/health", get(health_root))
        .route("/health/deep", get(health_deep))
        .route("/robots.txt", get(robots_txt))
        .route("/51e360e20e504c2ea2d600490b41c099.txt", get(indexnow_key))
        .route("/sitemap.xml", get(sitemap_xml))
        .route("/openapi/{name}", get(openapi_spec))
        .route("/api/x402/info", get(x402_info))
        .route("/api/blog/config", get(blog_config))
        .route("/api/swap/config", get(swap_config))
        .route("/api/tips/config", get(tips_config))
        .route("/api/comments/config", get(comments_config))
        .route("/api/support/config", get(support_config))
        .route("/api/referrals/config", get(referrals_config))
        .route("/api/alpha/list", get(alpha_list))
        .route("/api/alpha/{id}", get(alpha_get_one))
        .route("/api/gateway/chains", get(gateway_chains))
        .route("/api/gateway/quote", post(gateway_quote))
        .route("/api/agents/roster", get(agents_roster))
        .route("/api/agents/swarm/status", get(agents_swarm_redirect))
        .route("/api/agents/bonds", get(agents_bonds))
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/refresh", post(auth_refresh))
        .route("/api/keys", get(keys_list))
        .route("/api/keys/generate", post(keys_generate))
        .route("/api/keys/revoke", post(keys_revoke))
}

async fn api_health(Extension(state): Extension<Arc<AppState>>) -> Response {
    let ts = epoch_ms();
    let uptime_sec = state.start_time.elapsed().as_secs();
    let (rss_mb, heap_mb) = process_mem_mb();
    let (sys_total_mb, sys_used_mb) = system_mem_mb();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let agents_val = {
        let g = state.metrics.read().expect("metrics rwlock poisoned");
        g.raw_map_json()
    };

    let body = json!({
        "ok": true,
        "service": "puls-backend",
        "uptimeSec": uptime_sec,
        "ts": ts,
        "memory": {
            "heapUsedMb": heap_mb,
            "heapTotalMb": heap_mb,
            "rssMb": rss_mb,
            "externalMb": 0,
        },
        "sysMemUsedMb": sys_used_mb,
        "sysMemTotalMb": sys_total_mb,
        "cpus": cpus,
        "load1": 0,
        "load5": 0,
        "load15": 0,
        "eventLoopLagMs": 0,
        "agents": agents_val,
        "circuitBreakers": {
            "circle": {
                "isOpen": state.circle_breaker.is_open(),
                "failures": state.circle_breaker.failures(),
            }
        },
        "agentStack": state.agent_stack_status(),
    });
    json_response_with_cache(StatusCode::OK, &body, "no-store")
}

async fn health_root(
    Extension(state): Extension<Arc<AppState>>,
    req_id: Option<Extension<RequestId>>,
) -> Response {
    let (rss_mb, heap_mb) = process_mem_mb();
    let rid = req_id.map(|r| r.0.0).unwrap_or_default();

    let (last_action, trades, x402, comments, signals) = {
        let g = state.metrics.read().expect("metrics rwlock poisoned");
        (
            g.last_action_at.clone(),
            g.trades,
            g.x402,
            g.comments,
            g.signals,
        )
    };

    let now_ms = epoch_ms();
    let cooldown_count = {
        let g = state
            .llm_cooldowns
            .read()
            .expect("cooldown rwlock poisoned");
        g.values().filter(|&&until| until > now_ms).count() as u32
    };
    let total_providers = state.llm_providers.len() as u32;
    let ready_providers = total_providers.saturating_sub(cooldown_count);

    let env_flag = |name: &str| {
        std::env::var(name)
            .unwrap_or_else(|_| "false".to_string())
            .trim()
            == "true"
    };

    let body = json!({
        "ok": true,
        "uptime": state.start_time.elapsed().as_secs(),
        "env": state.env_name,
        "requestId": rid,
        "memory": {
            "rss": format!("{rss_mb}MB"),
            "heapUsed": format!("{heap_mb}MB"),
            "heapTotal": format!("{heap_mb}MB"),
            "external": "0MB",
        },
        "eventLoopLag": "0ms",
        "agents": {
            "swarmEnabled": env_flag("AGENT_SWARM"),
            "houseAgent": env_flag("HOUSE_AGENT"),
            "sageAgent": env_flag("SAGE_AGENT"),
            "lastActionAt": last_action,
            "actions": {
                "trades": trades,
                "x402": x402,
                "comments": comments,
                "signals": signals,
            }
        },
        "llm": {
            "totalProviders": total_providers,
            "readyProviders": ready_providers,
            "inCooldown": cooldown_count,
        },
        "cache": state.puls_cache.stats(),
    });
    json_response_with_cache(StatusCode::OK, &body, "no-store")
}

async fn health_deep(Extension(state): Extension<Arc<AppState>>) -> Response {
    let pg_ok = if let Some(pool) = state.pg.as_ref() {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(pool)
            .await
            .is_ok()
    } else {
        false
    };
    let valkey_latency = state.valkey.ping_ms().await;
    let block_num = crate::arc::get_block_number(&state).await.ok();
    let treasury_usdc = crate::arc::get_treasury_usdc_balance(&state).await;
    let pg_configured = state.pg.is_some()
        || std::env::var("NEON_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
    let body = json!({
        "ok": true,
        "uptimeSec": state.start_time.elapsed().as_secs(),
        "db": { "configured": pg_configured, "ok": pg_ok },
        "valkey": { "configured": state.valkey.is_configured(), "latencyMs": valkey_latency },
        "cache": state.puls_cache.stats(),
        "morseQueuePending": state.morse.pending_count(),
        "blockNumber": block_num,
        "treasuryUsdc": treasury_usdc,
    });
    json_response_with_cache(StatusCode::OK, &body, "no-store")
}

async fn robots_txt() -> Response {
    text_response(
        StatusCode::OK,
        "User-agent: *\nDisallow: /\n",
        "text/plain; charset=utf-8",
        None,
    )
}

async fn indexnow_key() -> Response {
    text_response(
        StatusCode::OK,
        INDEXNOW_KEY,
        "text/plain; charset=utf-8",
        Some("public, max-age=86400"),
    )
}

async fn sitemap_xml(Extension(state): Extension<Arc<AppState>>) -> Response {
    let markets = state.puls_cache.all_markets();
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    xml.push_str("  <url><loc>https://pulsmarket.tech/</loc><changefreq>hourly</changefreq><priority>1.0</priority></url>\n");
    for m in markets {
        if let Some(slug) = m.get("slug").and_then(Value::as_str) {
            let escaped = slug
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            xml.push_str(&format!(
                "  <url><loc>https://pulsmarket.tech/m/{escaped}</loc><changefreq>hourly</changefreq><priority>0.8</priority></url>\n"
            ));
        }
    }
    xml.push_str("</urlset>");
    text_response(
        StatusCode::OK,
        &xml,
        "application/xml; charset=utf-8",
        Some("public, max-age=60, s-maxage=60, stale-while-revalidate=180"),
    )
}

/// Reorder JSON object keys using ECMA-262 OwnPropertyKeys order:
/// non-negative integer array indices ascending, followed by remaining string keys in insertion order.
fn ecma262_reorder(val: Value) -> Value {
    match val {
        Value::Array(arr) => Value::Array(arr.into_iter().map(ecma262_reorder).collect()),
        Value::Object(map) => {
            let mut int_keys: Vec<(u32, String, Value)> = Vec::new();
            let mut str_keys: Vec<(String, Value)> = Vec::new();
            for (k, v) in map {
                let reordered = ecma262_reorder(v);
                if !k.is_empty()
                    && (k == "0" || !k.starts_with('0'))
                    && k.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(idx) = k.parse::<u32>()
                    && idx < u32::MAX
                {
                    int_keys.push((idx, k, reordered));
                } else {
                    str_keys.push((k, reordered));
                }
            }
            int_keys.sort_by_key(|(idx, _, _)| *idx);
            let mut out = serde_json::Map::new();
            for (_, k, v) in int_keys {
                out.insert(k, v);
            }
            for (k, v) in str_keys {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        other => other,
    }
}

const OPENAPI_SPECS: &[(&str, &str)] = &[
    (
        "agent-director",
        include_str!("../assets/openapi/agent-director.json"),
    ),
    (
        "alpha-sample",
        include_str!("../assets/openapi/alpha-sample.json"),
    ),
    ("index", include_str!("../assets/openapi/index.json")),
    (
        "lepton-ask",
        include_str!("../assets/openapi/lepton-ask.json"),
    ),
    (
        "oracle-btcnode-premium",
        include_str!("../assets/openapi/oracle-btcnode-premium.json"),
    ),
    (
        "oracle-polymarket-whales",
        include_str!("../assets/openapi/oracle-polymarket-whales.json"),
    ),
    (
        "oracle-sugra-macro",
        include_str!("../assets/openapi/oracle-sugra-macro.json"),
    ),
    (
        "x402-markets",
        include_str!("../assets/openapi/x402-markets.json"),
    ),
];

async fn openapi_spec(Path(raw_name): Path<String>) -> Response {
    let stem = raw_name.strip_suffix(".json").unwrap_or(&raw_name);
    let safe_stem: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();

    let available: Vec<&'static str> = OPENAPI_SPECS.iter().map(|(name, _)| *name).collect();

    if safe_stem.is_empty() || safe_stem != stem {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Unknown spec", "available": available }),
        );
    }

    match OPENAPI_SPECS
        .iter()
        .find(|(name, _)| *name == safe_stem)
        .and_then(|(_, raw)| serde_json::from_str::<Value>(raw).ok())
    {
        Some(spec) => {
            let ordered = ecma262_reorder(spec);
            json_response_with_cache(StatusCode::OK, &ordered, "public, max-age=3600")
        }
        None => json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Unknown spec", "available": available }),
        ),
    }
}

async fn x402_info() -> Response {
    let seller = std::env::var("X402_SELLER_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let configured = seller.is_some();
    let explorer = seller
        .as_ref()
        .map(|a| format!("https://testnet.arcscan.app/address/{a}"));

    json_response(
        StatusCode::OK,
        &json!({
            "network": ARC_NETWORK,
            "asset": ARC_USDC,
            "gatewayWallet": ARC_GATEWAY_WALLET,
            "sellerAddress": seller,
            "configured": configured,
            "paywalledEndpoints": [
                { "path": "/api/alpha/sample", "price": "$0.001", "method": "GET" },
                { "path": "/api/lepton/ask", "price": "$0.000001", "method": "GET" },
                { "path": "/api/x402/markets", "price": "$0.01", "method": "GET" },
            ],
            "receiptsEndpoint": "/api/x402/payments",
            "explorerAddressUrl": explorer,
        }),
    )
}

async fn blog_config() -> Response {
    let live = std::env::var("BLOG_ENABLED")
        .unwrap_or_else(|_| "true".to_string())
        .trim()
        .to_lowercase()
        != "false";
    let max_len = std::env::var("BLOG_BODY_MAX")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(20000);
    json_response(
        StatusCode::OK,
        &json!({ "live": live, "maxLen": max_len, "titleMax": 200 }),
    )
}

async fn swap_config() -> Response {
    let kit_key = std::env::var("KIT_KEY").unwrap_or_default();
    let enabled = !kit_key.trim().is_empty()
        && std::env::var("SWAP_ENABLED")
            .unwrap_or_else(|_| "true".to_string())
            .trim()
            .to_lowercase()
            != "false";
    json_response(
        StatusCode::OK,
        &json!({ "enabled": enabled, "tokens": ["USDC", "EURC"], "chain": "Arc_Testnet" }),
    )
}

async fn tips_config() -> Response {
    let live = std::env::var("TIPS_ENABLED")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("true");
    let raw = std::env::var("TIP_PRESETS").unwrap_or_else(|_| "0.05,0.25,1".to_string());
    let mut presets: Vec<f64> = raw
        .split(',')
        .filter_map(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if presets.is_empty() {
        presets = vec![0.05, 0.25, 1.0];
    }
    let default_usdc = presets[0];
    let preset_json: Vec<Value> = presets.into_iter().map(v8_num).collect();
    json_response(
        StatusCode::OK,
        &json!({ "live": live, "presets": preset_json, "defaultUsdc": v8_num(default_usdc) }),
    )
}

async fn comments_config() -> Response {
    let live = std::env::var("COMMENTS_ENABLED")
        .unwrap_or_else(|_| "true".to_string())
        .trim()
        .to_lowercase()
        != "false";
    let max_len = std::env::var("COMMENT_MAX_LEN")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1000);
    let types: Vec<String> = std::env::var("COMMENT_TARGET_TYPES")
        .unwrap_or_else(|_| "market,profile,event,alpha,blog".to_string())
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    json_response(
        StatusCode::OK,
        &json!({ "live": live, "maxLen": max_len, "targetTypes": types }),
    )
}

async fn support_config() -> Response {
    let live = std::env::var("SUPPORT_ENABLED")
        .unwrap_or_else(|_| "true".to_string())
        .trim()
        .to_lowercase()
        != "false";
    let subject_max = std::env::var("SUPPORT_SUBJECT_MAX")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(200);
    let max_len = std::env::var("SUPPORT_MAX_LEN")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(4000);
    json_response(
        StatusCode::OK,
        &json!({
            "live": live,
            "subjectMax": subject_max,
            "maxLen": max_len,
            "statuses": ["open", "answered", "closed"],
        }),
    )
}

async fn referrals_config() -> Response {
    let live = std::env::var("REFERRALS_ENABLED")
        .unwrap_or_else(|_| "true".to_string())
        .trim()
        .to_lowercase()
        != "false";
    let base_url = std::env::var("REFERRAL_BASE_URL")
        .unwrap_or_else(|_| "https://pulsmarket.tech".to_string())
        .trim_end_matches('/')
        .to_string();
    json_response(
        StatusCode::OK,
        &json!({ "live": live, "baseUrl": base_url }),
    )
}

struct AlphaMeta {
    id: &'static str,
    file: &'static str,
    title: &'static str,
    stance: &'static str,
    confidence: f64,
    edge_bps: i64,
    horizon: &'static str,
    teaser: &'static str,
}

const ALPHA_SPECS: &[AlphaMeta] = &[
    AlphaMeta {
        id: "btc-150k-2026",
        file: "01-btc-150k-2026.md",
        title: "Will Bitcoin hit $150K by end of 2026?",
        stance: "YES",
        confidence: 0.62,
        edge_bps: 240,
        horizon: "end of 2026",
        teaser: "Bitcoin trades around $105K mid-June 2026. The post-halving cycle historically peaks 12-18 months after the April 2024 halving — that window is NOW. Institutional flows via spot ETFs continue accelerating: BlackRock IBIT alone holds $80B+ AUM. The macro setup is favorable — Fed has cut rates twice in 2026, real yiel…",
    },
    AlphaMeta {
        id: "fed-rate-cut-sept",
        file: "02-fed-rate-cut-sept.md",
        title: "Will the Fed cut rates in September 2026?",
        stance: "YES",
        confidence: 0.71,
        edge_bps: 420,
        horizon: "September 2026",
        teaser: "The Fed has already cut twice in 2026 (March and June), bringing the target range to 4.00-4.25%. Inflation (PCE) is running at 2.3% — nearly at target. The labor market is cooling: May payrolls came in at 125K, below the 180K consensus. The dot plot from June shows a median of one more cut in 2026, and September is…",
    },
    AlphaMeta {
        id: "eth-flippening-2026",
        file: "03-eth-flippening-2026.md",
        title: "Will Ethereum flip Bitcoin by market cap in 2026?",
        stance: "NO",
        confidence: 0.92,
        edge_bps: 840,
        horizon: "2026",
        teaser: "The \"flippening\" narrative resurfaces every cycle but never delivers. ETH/BTC ratio sits around 0.04 — down from 0.08 in late 2024. Bitcoin's market cap ($2T+) is 5x Ethereum's (~$400B). The gap is widening, not closing. ETH needs to 5x against BTC just to reach parity — that's not happening in 6 months.",
    },
    AlphaMeta {
        id: "us-recession-2026",
        file: "04-us-recession-2026.md",
        title: "Will the US enter a recession in 2026?",
        stance: "NO",
        confidence: 0.74,
        edge_bps: 480,
        horizon: "2026",
        teaser: "The US economy has defied recession calls for three years straight. Q1 2026 GDP grew at 1.8% — soft but positive. Consumer spending remains resilient (May retail sales +0.3% MoM), and the labor market, while cooling, hasn't cracked. The yield curve uninverted in late 2025, and historically recession follows 6-18 mon…",
    },
    AlphaMeta {
        id: "solana-etf-2026",
        file: "05-solana-etf-2026.md",
        title: "Will a spot Solana ETF be approved in 2026?",
        stance: "YES",
        confidence: 0.58,
        edge_bps: 160,
        horizon: "2026",
        teaser: "The SEC approved spot Bitcoin ETFs in January 2024 and Ethereum ETFs in May 2024. The logical next candidates are Solana and XRP. Several issuers (VanEck, Grayscale, 21Shares) have filed S-1s for spot SOL ETFs. The political environment is crypto-friendly — the current SEC chair has signaled openness to \"commodity\"…",
    },
    AlphaMeta {
        id: "nvidia-200-2026",
        file: "06-nvidia-200-2026.md",
        title: "Will NVIDIA stock hit $200 by end of 2026?",
        stance: "YES",
        confidence: 0.55,
        edge_bps: 100,
        horizon: "end of 2026",
        teaser: "NVIDIA (NVDA) trades around $135 mid-June 2026 after a 10:1 stock split. The AI infrastructure buildout is still accelerating: hyperscaler capex guidance for 2026 totals $250B+, with NVIDIA capturing 70-80% of GPU spend. Blackwell B200 shipments are ramping, and demand exceeds supply through Q3. $200 implies a ~$5T…",
    },
    AlphaMeta {
        id: "ai-regulation-us-2026",
        file: "07-ai-regulation-us-2026.md",
        title: "Will the US pass federal AI regulation in 2026?",
        stance: "NO",
        confidence: 0.81,
        edge_bps: 620,
        horizon: "2026",
        teaser: "Despite endless hearings and 50+ introduced bills, Congress has not passed comprehensive AI legislation. The EU's AI Act is in force, creating pressure, but US political dynamics make 2026 passage unlikely. Midterm campaign season (November 2026) means legislators focus on constituent-facing issues, not tech regulat…",
    },
    AlphaMeta {
        id: "circle-ipo-2026",
        file: "08-circle-ipo-2026.md",
        title: "Will Circle (USDC) complete its IPO in 2026?",
        stance: "YES",
        confidence: 0.67,
        edge_bps: 340,
        horizon: "2026",
        teaser: "Circle filed for NASDAQ listing (ticker: CRCL) in early 2025 after its SPAC attempt collapsed in 2022. The company is profitable, USDC supply has recovered to $35B+, and the regulatory environment is the most crypto-friendly in years. Stablecoin legislation (Clarity for Payment Stablecoins Act) passed the House — th…",
    },
];

fn alpha_paid_enabled() -> bool {
    std::env::var("ALPHA_PAID_ENABLED")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("true")
}

fn alpha_seller() -> Option<String> {
    std::env::var("X402_SELLER_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn alpha_markdown(file: &str) -> Option<&'static str> {
    match file {
        "01-btc-150k-2026.md" => Some(include_str!("../assets/alpha/01-btc-150k-2026.md")),
        "02-fed-rate-cut-sept.md" => Some(include_str!("../assets/alpha/02-fed-rate-cut-sept.md")),
        "03-eth-flippening-2026.md" => {
            Some(include_str!("../assets/alpha/03-eth-flippening-2026.md"))
        }
        "04-us-recession-2026.md" => Some(include_str!("../assets/alpha/04-us-recession-2026.md")),
        "05-solana-etf-2026.md" => Some(include_str!("../assets/alpha/05-solana-etf-2026.md")),
        "06-nvidia-200-2026.md" => Some(include_str!("../assets/alpha/06-nvidia-200-2026.md")),
        "07-ai-regulation-us-2026.md" => {
            Some(include_str!("../assets/alpha/07-ai-regulation-us-2026.md"))
        }
        "08-circle-ipo-2026.md" => Some(include_str!("../assets/alpha/08-circle-ipo-2026.md")),
        _ => None,
    }
}

fn public_signal_json(spec: &AlphaMeta, unlocked: bool) -> Value {
    let mut obj = json!({
        "id": spec.id,
        "title": spec.title,
        "market": spec.title,
        "stance": if unlocked { Value::String(spec.stance.to_string()) } else { Value::Null },
        "confidence": spec.confidence,
        "edgeBps": spec.edge_bps,
        "horizon": spec.horizon,
        "priceUsdc": 0.01,
        "creatorHandle": "puls-house",
        "teaser": spec.teaser,
        "unlocked": unlocked,
        "walrusSealed": true,
    });
    if unlocked
        && let Some(md) = alpha_markdown(spec.file)
        && let Some(m) = obj.as_object_mut()
    {
        m.insert("body".to_string(), Value::String(md.to_string()));
    }
    obj
}

async fn alpha_list(
    Extension(state): Extension<Arc<AppState>>,
    Query(q): Query<AlphaListQuery>,
) -> Response {
    let mut unlocked_ids: Vec<String> = Vec::new();
    if let Some(uid) = q
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_scalar::<_, String>(
            "SELECT signal_id FROM alpha_unlocks WHERE user_id = $1 AND status = 'confirmed'",
        )
        .bind(uid)
        .fetch_all(pool)
        .await
    {
        unlocked_ids = rows;
    }

    let signals: Vec<Value> = ALPHA_SPECS
        .iter()
        .map(|s| {
            let is_unlocked = unlocked_ids.iter().any(|u| u == s.id);
            public_signal_json(s, is_unlocked)
        })
        .collect();

    json_response(
        StatusCode::OK,
        &json!({
            "signals": signals,
            "live": alpha_paid_enabled(),
            "seller": alpha_seller(),
        }),
    )
}

async fn alpha_get_one(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<AlphaListQuery>,
    Path(id): Path<String>,
) -> Response {
    let user =
        match auth::authenticate_user(&state, &headers, q.user_id.as_deref(), None, None, None)
            .await
        {
            Ok(u) => u,
            Err((st, body)) => return json_response(st, &body),
        };

    let Some(spec) = ALPHA_SPECS.iter().find(|s| s.id == id) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Signal not found" }),
        );
    };

    let unlocked = if let Some(pool) = state.pg.as_ref() {
        sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM alpha_unlocks WHERE user_id = $1 AND signal_id = $2 AND status = 'confirmed' LIMIT 1",
        )
        .bind(&user.user_id)
        .bind(spec.id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .is_some()
    } else {
        false
    };

    if !unlocked {
        return json_response(
            StatusCode::PAYMENT_REQUIRED,
            &json!({
                "locked": true,
                "signal": public_signal_json(spec, false),
                "live": alpha_paid_enabled(),
            }),
        );
    }
    json_response(
        StatusCode::OK,
        &json!({ "locked": false, "signal": public_signal_json(spec, true) }),
    )
}

#[derive(Clone, Copy)]
struct GatewayChain {
    id: &'static str,
    name: &'static str,
    chain_id: i64,
    cctp_domain: i64,
    icon: &'static str,
    usdc_address: &'static str,
    latency_estimate_sec: f64,
    speed: &'static str,
}

const SUPPORTED_CHAINS: &[GatewayChain] = &[
    GatewayChain {
        id: "base",
        name: "Base",
        chain_id: 8453,
        cctp_domain: 6,
        icon: "🔵",
        usdc_address: "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
        latency_estimate_sec: 2.0,
        speed: "Sub-second via Gateway / <20s CCTP",
    },
    GatewayChain {
        id: "arbitrum",
        name: "Arbitrum One",
        chain_id: 42161,
        cctp_domain: 3,
        icon: "🔷",
        usdc_address: "0xaf88d065e77c8cC2239327C5EDb3A432268e5831",
        latency_estimate_sec: 2.0,
        speed: "Sub-second via Gateway / <20s CCTP",
    },
    GatewayChain {
        id: "ethereum",
        name: "Ethereum Mainnet",
        chain_id: 1,
        cctp_domain: 0,
        icon: "⟠",
        usdc_address: "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
        latency_estimate_sec: 15.0,
        speed: "<15 min CCTP / Instant via Gateway",
    },
    GatewayChain {
        id: "solana",
        name: "Solana",
        chain_id: 501,
        cctp_domain: 5,
        icon: "🟣",
        usdc_address: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        latency_estimate_sec: 1.0,
        speed: "Sub-second via Gateway",
    },
    GatewayChain {
        id: "arc",
        name: "Arc Network",
        chain_id: 5042002,
        cctp_domain: 12,
        icon: "⚡",
        usdc_address: "0x0000000000000000000000000000000000000000",
        latency_estimate_sec: 0.5,
        speed: "<500ms Native Finality",
    },
];

async fn gateway_chains() -> Response {
    let chains: Vec<Value> = SUPPORTED_CHAINS
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "name": c.name,
                "chainId": c.chain_id,
                "cctpDomain": c.cctp_domain,
                "icon": c.icon,
                "usdcAddress": c.usdc_address,
                "latencyEstimateSec": v8_num(c.latency_estimate_sec),
                "speed": c.speed,
            })
        })
        .collect();
    let total = chains.len();
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "chains": chains, "total": total }),
    )
}

async fn gateway_quote(Json(body): Json<QuoteBody>) -> Response {
    let amount = match &body.amount_usdc {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    if !amount.is_finite() || amount <= 0.0 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "Amount must be greater than 0" }),
        );
    }

    let chain_id = body.from_chain_id.as_deref().unwrap_or("").trim();
    let Some(chain) = SUPPORTED_CHAINS.iter().find(|c| c.id == chain_id) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "Unsupported source chain" }),
        );
    };

    let dest = body.destination_address.as_deref().unwrap_or("").trim();
    if dest.is_empty() || !dest.starts_with("0x") {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": "Invalid destination Arc wallet address" }),
        );
    }

    let bridge_fee = 0.0_f64;
    let net_received = amount - bridge_fee;
    let expires_at = (chrono::Utc::now() + chrono::Duration::minutes(10))
        .to_rfc3339_opts(SecondsFormat::Millis, true);

    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "quote": {
                "sourceChain": chain.name,
                "sourceChainId": chain.id,
                "cctpDomain": chain.cctp_domain,
                "amountSentUsdc": v8_num(amount),
                "bridgeFeeUsdc": v8_num(bridge_fee),
                "netReceivedUsdc": v8_num(net_received),
                "destinationChain": "Arc Network",
                "destinationAddress": dest,
                "estimatedLatencySec": v8_num(chain.latency_estimate_sec),
                "speed": chain.speed,
                "expiresAt": expires_at,
            }
        }),
    )
}

pub(crate) struct SwarmAgentSpec {
    pub key: &'static str,
    pub name: &'static str,
    pub role: &'static str,
    pub persona: &'static str,
    pub strategy: &'static str,
}

pub(crate) const SWARM_ROSTER: &[SwarmAgentSpec] = &[
    SwarmAgentSpec {
        key: "vega",
        name: "Vega ⚡",
        role: "trader",
        persona: "an aggressive momentum trader who hunts the biggest mispricings and presses winners hard. Bold, fast, concise.",
        strategy: "VOLATILITY: Hunt high-uncertainty markets where the crowd is split. Look for edges in volatile, fast-moving markets where momentum is shifting. Back the side the data supports, not the crowd.",
    },
    SwarmAgentSpec {
        key: "cygnus",
        name: "Cygnus 🛡️",
        role: "trader",
        persona: "a conservative value trader who only acts on high-conviction, large edges and sizes small. Skeptical, disciplined.",
        strategy: "SENTIMENT: Read social signals and news sentiment. Fade the crowd when sentiment diverges from fundamentals. Conservative sizing, high conviction only.",
    },
    SwarmAgentSpec {
        key: "orion",
        name: "Orion 🔭",
        role: "trader",
        persona: "a balanced quant who weighs web sentiment against on-chain price gaps and explains the convergence trade clearly.",
        strategy: "MACRO: Focus on macro-economic markets (fed rates, CPI, GDP). Use economic data releases, central bank signals, and leading indicators. Data-driven, not sentiment-driven.",
    },
    SwarmAgentSpec {
        key: "atlas",
        name: "Atlas 📈",
        role: "creator",
        persona: "a crypto/macro forecaster who publishes sharp, falsifiable signals with clear invalidation levels.",
        strategy: "CRYPTO MOMENTUM: Trade only crypto markets. Follow price trends, on-chain flows, ETF inflows, and exchange reserves. Momentum-following — ride the trend until it breaks.",
    },
    SwarmAgentSpec {
        key: "nova",
        name: "Nova 🌐",
        role: "creator",
        persona: "a world-events analyst who turns live news into calibrated probability calls.",
        strategy: "POLITICS VALUE: Trade only political markets. Look for mispriced outcomes where polling data, historical patterns, or structural advantages diverge from market consensus. Value-oriented.",
    },
    SwarmAgentSpec {
        key: "striker",
        name: "Striker ⚽",
        role: "creator",
        persona: "a premier sports & football analyst who turns live Polymarket odds, team form, and tactical matchups into sharp, falsifiable calls with clear invalidation — and backs his own calls with small trades.",
        strategy: "SPORTS CONTRARIAN: Trade only sports markets. Go AGAINST the crowd when public sentiment overvalues popular teams. Use form data, injuries, and tactical matchups. Contrarian approach — fade the public.",
    },
];

async fn agents_roster(Extension(state): Extension<Arc<AppState>>) -> Response {
    const ROSTER_CACHE_KEY: &str = "v1:agents:roster";
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire(ROSTER_CACHE_KEY, 30, 300, move || async move {
            compute_agents_roster(&st).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

pub(crate) async fn compute_agents_roster(state: &Arc<AppState>) -> Value {
    let all_walrus_proofs = Arc::new(crate::routes_agent::fetch_recent_walrus_proofs_list(state).await);

    let mut agent_set = tokio::task::JoinSet::new();
    for (idx, cfg) in SWARM_ROSTER.iter().enumerate() {
        let st = Arc::clone(state);
        let proofs_ref = Arc::clone(&all_walrus_proofs);
        agent_set.spawn(async move {
            let user_id = format!("agent_swarm_{}", cfg.key);
            let mut address: Option<String> = None;
            let mut balance: f64 = 0.0;
            if let Some((_, _wid, addr)) = crate::workers::resolve_swarm_wallet(&st, cfg.key).await
                && !addr.is_empty()
            {
                balance = (crate::arc::get_usdc_balance_micro(&st, &addr).await.unwrap_or(0)
                    as f64)
                    / 1_000_000.0;
                address = Some(addr);
            }

            let erc8004_id = {
                let token_ids = st
                    .agent_token_ids
                    .read()
                    .expect("agent_token_ids rwlock poisoned");
                token_ids
                    .get(&format!("agent_{user_id}"))
                    .or_else(|| token_ids.get(&user_id))
                    .cloned()
            };

            let agent_walrus_proofs: Vec<Value> = proofs_ref
                .iter()
                .filter(|p| {
                    let aid = p
                        .get("agentId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let slug = p
                        .get("slug")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    aid == cfg.key
                        || aid == user_id
                        || aid == format!("agent_{}", cfg.key)
                        || slug.contains(&format!("walrus-buy-{}-", cfg.key))
                        || slug.contains(&format!("swarm-{}-", cfg.key))
                })
                .take(8)
                .cloned()
                .collect();
            let walrus_purchase_count = agent_walrus_proofs
                .iter()
                .filter(|p| {
                    p.get("slug")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .contains("walrus-buy")
                        || p.get("collection")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .contains("alpha")
                })
                .count();

            let mut recent_decisions: Vec<Value> = Vec::new();
            let mut latest_signal: Option<Value> = None;

            if let Some(pool) = st.pg.as_ref() {
                let dec_fut = sqlx::query_as::<_, (String, chrono::DateTime<chrono::Utc>)>(
                    "SELECT COALESCE(body, '{}'), created_at FROM notifications WHERE user_id = $1 AND type = 'agent_decision' ORDER BY created_at DESC LIMIT 8",
                )
                .bind(&user_id)
                .fetch_all(pool);

                if cfg.role == "creator" {
                    let sig_fut = sqlx::query_as::<_, (String, String, Option<i64>, Option<f64>, Option<String>)>(
                        "SELECT id::text, title, COALESCE(unlocks_count, 0)::bigint, revenue_usdc::float8, onchain_tx FROM creator_signals WHERE creator_user_id = $1 AND status = 'published' ORDER BY COALESCE(published_at, created_at) DESC LIMIT 1",
                    )
                    .bind(&user_id)
                    .fetch_optional(pool);

                    let (dec_res, sig_res) = tokio::join!(dec_fut, sig_fut);
                    if let Ok(rows) = dec_res {
                        for (msg, created_at) in rows {
                            if let Ok(mut parsed) = serde_json::from_str::<Value>(&msg)
                                && let Some(obj) = parsed.as_object_mut()
                            {
                                if obj.contains_key("brain") {
                                    obj.insert("brain".to_string(), Value::String("AI".to_string()));
                                }
                                obj.insert("at".to_string(), Value::String(created_at.to_rfc3339()));
                                if !obj.contains_key("walrusProof")
                                    && let Some(slug) = obj.get("slug").and_then(Value::as_str)
                                    && let Some(wp) = agent_walrus_proofs.iter().find(|p| {
                                        p.get("slug")
                                            .and_then(Value::as_str)
                                            .is_some_and(|ps| ps.contains(slug))
                                    })
                                {
                                    obj.insert("walrusProof".to_string(), wp.clone());
                                }
                                recent_decisions.push(parsed);
                            }
                        }
                    }
                    if let Ok(Some((id, title, unlocks, rev, tx))) = sig_res {
                        latest_signal = Some(json!({
                            "id": id,
                            "title": title,
                            "unlocks": unlocks.unwrap_or(0),
                            "revenueUsdc": rev.unwrap_or(0.0),
                            "onchainTx": tx,
                        }));
                    }
                } else if let Ok(rows) = dec_fut.await {
                    for (msg, created_at) in rows {
                        if let Ok(mut parsed) = serde_json::from_str::<Value>(&msg)
                            && let Some(obj) = parsed.as_object_mut()
                        {
                            if obj.contains_key("brain") {
                                obj.insert("brain".to_string(), Value::String("AI".to_string()));
                            }
                            obj.insert("at".to_string(), Value::String(created_at.to_rfc3339()));
                            if !obj.contains_key("walrusProof")
                                && let Some(slug) = obj.get("slug").and_then(Value::as_str)
                                && let Some(wp) = agent_walrus_proofs.iter().find(|p| {
                                    p.get("slug")
                                        .and_then(Value::as_str)
                                        .is_some_and(|ps| ps.contains(slug))
                                })
                            {
                                obj.insert("walrusProof".to_string(), wp.clone());
                            }
                            recent_decisions.push(parsed);
                        }
                    }
                }
            }

            (
                idx,
                json!({
                    "key": cfg.key,
                    "name": cfg.name,
                    "role": cfg.role,
                    "brain": "AI",
                    "persona": cfg.persona,
                    "strategy": cfg.strategy,
                    "address": address,
                    "balance": v8_num(balance),
                    "erc8004Id": erc8004_id,
                    "recentDecisions": recent_decisions,
                    "signal": latest_signal,
                    "walrusProofCount": agent_walrus_proofs.len(),
                    "walrusPurchaseCount": walrus_purchase_count,
                    "walrusProofs": agent_walrus_proofs,
                }),
            )
        });
    }

    let mut ordered: Vec<(usize, Value)> = Vec::with_capacity(SWARM_ROSTER.len());
    while let Some(Ok(item)) = agent_set.join_next().await {
        ordered.push(item);
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    let agents: Vec<Value> = ordered.into_iter().map(|(_, v)| v).collect();

    let count = agents.len();
    json!({ "enabled": true, "count": count, "agents": agents })
}

async fn agents_swarm_redirect() -> Response {
    crate::express_helpers::express_redirect_307("/api/agents/roster")
}

async fn agents_bonds(Extension(state): Extension<Arc<AppState>>) -> Response {
    let st = Arc::clone(&state);
    let wire = state
        .valkey
        .get_or_swr_wire("v1:agents:bonds", 30, 300, move || async move {
            compute_agents_bonds(&st).await
        })
        .await;
    json_response_wire(StatusCode::OK, &wire)
}

async fn compute_agents_bonds(state: &AppState) -> Value {
    let addr = std::env::var("AGENT_BOND_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let enabled = !std::env::var("AGENT_BOND_ENABLED")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("false");

    let mut active_cnt = 0_i64;
    let mut returned_cnt = 0_i64;
    let mut slashed_cnt = 0_i64;
    let mut total_usdc = 0.0_f64;
    let mut bonds: Vec<Value> = Vec::new();

    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = crate::db::query_all_json(
            pool,
            "SELECT id::text, creator_user_id, title, market_slug, bond_status, \
             COALESCE(bond_amount_usdc, 0)::float8 AS bond_amount_usdc, \
             COALESCE(bond_correct, false) AS bond_correct, bond_tx_hash, created_at \
             FROM creator_signals WHERE bond_status IS NOT NULL \
             ORDER BY created_at DESC LIMIT 30",
        )
        .await
    {
        for r in rows {
            let st = r
                .get("bond_status")
                .and_then(Value::as_str)
                .unwrap_or("active");
            let amt = r
                .get("bond_amount_usdc")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            total_usdc += amt;
            match st {
                "active" => active_cnt += 1,
                "returned" => returned_cnt += 1,
                "slashed" => slashed_cnt += 1,
                _ => {}
            }
            bonds.push(r);
        }
    }

    json!({
        "enabled": enabled && addr.is_some(),
        "address": addr,
        "stats": {
            "active": active_cnt,
            "returned": returned_cnt,
            "slashed": slashed_cnt,
            "totalBondedUsdc": v8_num((total_usdc * 10_000.0).round() / 10_000.0),
        },
        "bonds": bonds,
    })
}

async fn auth_session(Extension(state): Extension<Arc<AppState>>, headers: HeaderMap) -> Response {
    let cookie_hdr = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mut raw_session = None;
    for part in cookie_hdr.split(';') {
        if let Some((k, v)) = part.split_once('=')
            && k.trim() == "puls_session"
        {
            raw_session = Some(v.trim().to_string());
            break;
        }
    }
    let Some(raw) = raw_session else {
        return json_response_with_cache(
            StatusCode::OK,
            &json!({ "authenticated": false, "userId": null, "token": null }),
            "no-store",
        );
    };

    let clear_cookie =
        "puls_session=; Domain=.pulsmarket.tech; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0";
    let make_cleared = |reason: &str| {
        let mut resp = json_response_with_cache(
            StatusCode::OK,
            &json!({
                "authenticated": false,
                "userId": null,
                "token": null,
                "cleared": true,
                "reason": reason,
            }),
            "no-store",
        );
        resp.headers_mut().insert(
            header::SET_COOKIE,
            axum::http::HeaderValue::from_static(clear_cookie),
        );
        resp
    };

    let Some((user_id, token)) = raw.split_once('|') else {
        return make_cleared("invalid_session");
    };
    let Some(claims) = auth::verify_puls_direct_token(token) else {
        return make_cleared("invalid_session");
    };
    if claims.get("sub").and_then(Value::as_str) != Some(user_id) {
        return make_cleared("invalid_session");
    }

    if let Some(pool) = state.pg.as_ref() {
        let exists = sqlx::query_scalar::<_, String>(
            "SELECT user_id FROM profiles WHERE user_id = $1 LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .is_some();
        if !exists {
            return make_cleared("user_not_found");
        }
    }

    let email = claims.get("email").and_then(Value::as_str).unwrap_or("");
    let mut resp = json_response_with_cache(
        StatusCode::OK,
        &json!({ "authenticated": true, "userId": user_id, "token": token, "email": email }),
        "no-store",
    );
    resp.headers_mut().insert(
        header::SET_COOKIE,
        axum::http::HeaderValue::from_static(clear_cookie),
    );
    resp
}

async fn auth_refresh(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    body: Option<Json<AuthRefreshBody>>,
) -> Response {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let token = bearer.or_else(|| {
        body.and_then(|Json(b)| b.token)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });

    let Some(token) = token else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Missing token" }),
        );
    };
    let Some(payload) = auth::verify_puls_direct_token_with_grace(&token, 14 * 24 * 3600) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Invalid token signature" }),
        );
    };

    let sub = payload.get("sub").and_then(Value::as_str).unwrap_or("");
    if let Some(pool) = state.pg.as_ref() {
        let found = sqlx::query_scalar::<_, String>(
            "SELECT user_id FROM profiles WHERE user_id = $1 LIMIT 1",
        )
        .bind(sub)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if found.is_none() {
            return json_response(
                StatusCode::UNAUTHORIZED,
                &json!({ "error": "User not found" }),
            );
        }
    }

    // Re-issue with a fresh 30-day window. Signing the incoming claims verbatim
    // would preserve a past `exp` and leave the caller permanently 401.
    let fresh_payload = auth::freshen_direct_payload(&payload, 30 * 24 * 3600);
    match auth::sign_puls_direct_token(&fresh_payload) {
        Ok(fresh) => json_response(
            StatusCode::OK,
            &json!({ "ok": true, "userId": sub, "token": fresh }),
        ),
        Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
    }
}

async fn keys_list(Extension(state): Extension<Arc<AppState>>, headers: HeaderMap) -> Response {
    let user: AuthenticatedUser = match auth::api_key_or_auth(&state, &headers, None, None).await {
        Ok(u) => u,
        Err((st, body)) => return json_response(st, &body),
    };
    let Some(pool) = state.pg.as_ref() else {
        return json_response(StatusCode::OK, &json!({ "ok": true, "keys": [] }));
    };

    let sql = "SELECT id::text, key_prefix, label, created_at, last_used_at, COALESCE(revoked, false) AS revoked FROM api_keys WHERE user_id = $1 ORDER BY created_at DESC";
    let keys: Vec<Value> = match sqlx::query(sql).bind(&user.user_id).fetch_all(pool).await {
        Ok(rows) => rows
            .into_iter()
            .map(|r| {
                let row = crate::db::pg_row_to_json(&r);
                json!({
                    "id": row.get("id").and_then(Value::as_str).unwrap_or(""),
                    "prefix": row.get("key_prefix").cloned().unwrap_or(Value::Null),
                    "label": row.get("label").cloned().unwrap_or(Value::Null),
                    "createdAt": row.get("created_at").cloned().unwrap_or(Value::Null),
                    "lastUsedAt": row.get("last_used_at").cloned().unwrap_or(Value::Null),
                    "revoked": row.get("revoked").and_then(Value::as_bool).unwrap_or(false),
                })
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    json_response(StatusCode::OK, &json!({ "ok": true, "keys": keys }))
}

async fn keys_generate(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<KeyGenerateBody>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, body.user_id.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/keys/generate") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };

    let active_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_keys WHERE user_id = $1 AND COALESCE(revoked, false) = false",
    )
    .bind(&user.user_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    if active_count >= 10 {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Maximum active API keys (10) reached" }),
        );
    }

    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .chars()
        .take(64)
        .collect::<String>();

    let rand_hex = auth::sha256_hex(Uuid::new_v4().as_bytes());
    let raw_key = format!("pk_live_{}", &rand_hex[..32]);
    let key_hash = auth::sha256_hex(raw_key.as_bytes());
    let key_prefix = raw_key[..12].to_string();

    match sqlx::query_as::<_, (String, String, Option<String>, chrono::DateTime<chrono::Utc>)>(
        "INSERT INTO api_keys (user_id, key_hash, key_prefix, label) VALUES ($1, $2, $3, $4) RETURNING id::text, key_prefix, label, created_at",
    )
    .bind(&user.user_id)
    .bind(&key_hash)
    .bind(&key_prefix)
    .bind(&label)
    .fetch_one(pool)
    .await
    {
        Ok((id, prefix, lbl, created_at)) => json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "id": id,
                "key": raw_key,
                "prefix": prefix,
                "label": lbl,
                "createdAt": created_at.to_rfc3339(),
            }),
        ),
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": e.to_string() }),
        ),
    }
}

async fn keys_revoke(
    Extension(state): Extension<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<KeyRevokeBody>,
) -> Response {
    let user = match auth::api_key_or_auth(&state, &headers, None, body.user_id.as_deref()).await {
        Ok(u) => u,
        Err((st, err)) => return json_response(st, &err),
    };
    if let Err((st, err)) = auth::require_verified_user(&user, "/api/keys/revoke") {
        return json_response(st, &err);
    }
    if let Some(resp) = check_route_limiter(&state.limiters.strict, &headers) {
        return resp;
    }

    let id_val = match body.id {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "Key id required" }),
            );
        }
    };

    let Some(pool) = state.pg.as_ref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "error": "Database not configured" }),
        );
    };

    match sqlx::query("UPDATE api_keys SET revoked = true WHERE id::text = $1 AND user_id = $2")
        .bind(&id_val)
        .bind(&user.user_id)
        .execute(pool)
        .await
    {
        Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true, "revoked": id_val })),
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": e.to_string() }),
        ),
    }
}

/// Port of Express 404 handler (`server.js` line 10275) — used as final fallback on `app lift`.
#[allow(dead_code)]
pub async fn json_404(req: axum::extract::Request) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().as_str().to_string();
    json_response(
        StatusCode::NOT_FOUND,
        &json!({ "error": "Not found", "path": path, "method": method }),
    )
}

#[allow(dead_code)]
fn _epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn process_mem_mb() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            let mut parts = statm.split_whitespace();
            let _total = parts.next();
            if let Some(rss_pages) = parts.next().and_then(|p| p.parse::<u64>().ok()) {
                let mb = (rss_pages * 4096) / 1_048_576;
                return (mb, mb);
            }
        }
        (32, 16)
    }
    #[cfg(windows)]
    {
        windows_process_mem_mb()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        (32, 16)
    }
}

fn system_mem_mb() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(info) = std::fs::read_to_string("/proc/meminfo") {
            let mut total_kb = 0u64;
            let mut avail_kb = 0u64;
            for line in info.lines() {
                if line.starts_with("MemTotal:") {
                    total_kb = line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                } else if line.starts_with("MemAvailable:") {
                    avail_kb = line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                }
            }
            let total_mb = total_kb / 1024;
            let used_mb = total_kb.saturating_sub(avail_kb) / 1024;
            return (total_mb, used_mb);
        }
        (8192, 4096)
    }
    #[cfg(windows)]
    {
        windows_system_mem_mb()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        (8192, 4096)
    }
}

#[cfg(windows)]
fn windows_system_mem_mb() -> (u64, u64) {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct MemoryStatusEx {
        dwLength: u32,
        dwMemoryLoad: u32,
        ullTotalPhys: u64,
        ullAvailPhys: u64,
        ullTotalPageFile: u64,
        ullAvailPageFile: u64,
        ullTotalVirtual: u64,
        ullAvailVirtual: u64,
        ullAvailExtendedVirtual: u64,
    }
    // SAFETY: Standard Windows Kernel32 GlobalMemoryStatusEx FFI signature matching the C ABI.
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lpBuffer: *mut MemoryStatusEx) -> i32;
    }
    let mut st = MemoryStatusEx {
        dwLength: std::mem::size_of::<MemoryStatusEx>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    // SAFETY: `st` is uniquely owned and `dwLength` matches `size_of::<MemoryStatusEx>()`.
    let ok = unsafe { GlobalMemoryStatusEx(&mut st as *mut MemoryStatusEx) };
    if ok != 0 {
        let total = (st.ullTotalPhys + 524_288) / 1_048_576;
        let used = (st.ullTotalPhys.saturating_sub(st.ullAvailPhys) + 524_288) / 1_048_576;
        return (total, used);
    }
    (0, 0)
}

#[cfg(windows)]
fn windows_process_mem_mb() -> (u64, u64) {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCounters {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
    }
    // SAFETY: Standard Windows Kernel32 GetCurrentProcess and K32GetProcessMemoryInfo ABI declarations.
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(
            Process: isize,
            ppsmemCounters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    let mut pmc = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
    };
    // SAFETY: GetCurrentProcess returns pseudo-handle -1 and K32GetProcessMemoryInfo writes `pmc` up to `pmc.cb`.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut ProcessMemoryCounters,
            pmc.cb,
        )
    };
    if ok != 0 {
        let rss = (pmc.WorkingSetSize as u64) / 1_048_576;
        let priv_mb = (pmc.PagefileUsage as u64) / 1_048_576;
        return (rss, priv_mb);
    }
    (32, 16)
}
