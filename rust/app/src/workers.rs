use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use alloy::primitives::U256;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

use crate::arc;
use crate::circle;
use crate::express_helpers::v8_num;
use crate::morse::{PROOF_TYPE_AI_TRADE_RECEIPT, RecordProofInput};
use crate::ops::{self, GammaResolution};
use crate::research;
use crate::state::{AppState, background_enabled, epoch_ms, events};
use crate::walrus_memory::{self, DeliveredMemoryContext, MemoryEvalTrace};

#[derive(Clone, Debug, Serialize)]
pub struct SwarmAgentSpec {
    pub key: &'static str,
    pub name: &'static str,
    pub role: &'static str,
    pub strategy: &'static str,
    pub persona: &'static str,
    pub brain: &'static str,
}

pub const SWARM_AGENTS: &[SwarmAgentSpec] = &[
    SwarmAgentSpec {
        key: "vega",
        name: "Vega ⚡",
        role: "trader",
        strategy: "momentum + calibrated edge",
        persona: "Sharp quantitative momentum trader hunting mispriced probabilities with disciplined Brier calibration.",
        brain: "fast",
    },
    SwarmAgentSpec {
        key: "cygnus",
        name: "Cygnus 🛡️",
        role: "trader",
        strategy: "contrarian mean-reversion + risk-first",
        persona: "Risk-averse contrarian macro analyst demanding wide edge and shallow LMSR impact.",
        brain: "heavy",
    },
    SwarmAgentSpec {
        key: "orion",
        name: "Orion 🔭",
        role: "trader",
        strategy: "deep research + fundamental event catalysis",
        persona: "Deep-web investigative forecaster triangulating primary reports before allocating USDC.",
        brain: "heavy",
    },
    SwarmAgentSpec {
        key: "atlas",
        name: "Atlas 📈",
        role: "creator",
        strategy: "macro thesis publishing",
        persona: "Macro & crypto strategist publishing structured probabilistic signals backed by real sources.",
        brain: "heavy",
    },
    SwarmAgentSpec {
        key: "nova",
        name: "Nova 🌐",
        role: "creator",
        strategy: "geopolitical + policy signal curator",
        persona: "Policy and geopolitical specialist synthesizing primary news flows into crisp forecasts.",
        brain: "heavy",
    },
    SwarmAgentSpec {
        key: "striker",
        name: "Striker ⚽",
        role: "creator",
        strategy: "sports + live event alpha",
        persona: "Sports & live tournaments quant pricing injury, form, and venue catalysts.",
        brain: "heavy",
    },
];

pub fn find_swarm_agent(key: &str) -> Option<&'static SwarmAgentSpec> {
    let clean = key
        .trim()
        .strip_prefix("agent_agent_swarm_")
        .or_else(|| key.trim().strip_prefix("agent_swarm_"))
        .or_else(|| key.trim().strip_prefix("agent_"))
        .unwrap_or(key.trim());
    SWARM_AGENTS
        .iter()
        .find(|a| a.key.eq_ignore_ascii_case(clean))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpgradedDecisionOutput {
    pub agent_key: String,
    pub slug: String,
    pub question: String,
    pub side: String,
    pub raw_confidence: u64,
    pub calibrated_confidence: u64,
    pub market_prior: f64,
    pub kelly_usdc: f64,
    pub final_usdc: f64,
    pub lmsr_impact: research::LmsrImpactReport,
    pub brier: research::BrierCalibrationReport,
    pub reasoning: String,
    pub counterargument: String,
    pub risk_note: String,
    pub sources: Vec<research::ResearchSource>,
    pub memory_eval: Option<MemoryEvalTrace>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryAbEvalOutput {
    pub agent_key: String,
    pub agent_name: String,
    pub role: String,
    pub strategy: String,
    pub slug: String,
    pub question: String,
    pub market_yes: f64,
    pub no_memory_run: UpgradedDecisionOutput,
    pub with_memory_run: UpgradedDecisionOutput,
    pub memory_eval: MemoryEvalTrace,
    pub delta: Value,
}

pub struct MarketCandidate<'a> {
    pub slug: &'a str,
    pub question: &'a str,
    pub pm_yes: f64,
    pub yes_shares: f64,
    pub no_shares: f64,
    pub liquidity_b: f64,
}

#[derive(Clone, Debug)]
struct GammaCandidate {
    slug: String,
    question: String,
    pm_yes: f64,
    deadline: u64,
}

type SwarmWalletMap = HashMap<String, (String, String, String)>;

static SWARM_WALLET_CACHE: OnceLock<RwLock<SwarmWalletMap>> = OnceLock::new();

fn swarm_wallet_cache() -> &'static RwLock<SwarmWalletMap> {
    SWARM_WALLET_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

static SWARM_CYCLE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn swarm_cycle_lock() -> &'static Mutex<()> {
    SWARM_CYCLE_LOCK.get_or_init(|| Mutex::new(()))
}

/// Resolve `(wallet_owner_key, wallet_id, address)` for a swarm agent across historical DB prefixes.
pub(crate) async fn resolve_swarm_wallet(
    state: &AppState,
    agent_key: &str,
) -> Option<(String, String, String)> {
    let clean = agent_key
        .trim()
        .strip_prefix("agent_agent_swarm_")
        .or_else(|| agent_key.trim().strip_prefix("agent_swarm_"))
        .or_else(|| agent_key.trim().strip_prefix("agent_"))
        .unwrap_or(agent_key.trim())
        .to_ascii_lowercase();
    if clean.is_empty() {
        return None;
    }

    if let Some(hit) = swarm_wallet_cache().read().await.get(&clean).cloned() {
        return Some(hit);
    }

    let candidates = [
        format!("agent_agent_swarm_{clean}"),
        format!("agent_swarm_{clean}"),
        format!("agent_{clean}"),
    ];
    for owner_key in candidates {
        if let Some(wid) = circle::get_wallet_id(state, &owner_key).await {
            let addr = circle::get_wallet_info(state, &wid).await.address;
            if !addr.is_empty() {
                let entry = (owner_key, wid, addr);
                swarm_wallet_cache()
                    .write()
                    .await
                    .insert(clean, entry.clone());
                return Some(entry);
            }
        }
    }
    None
}

/// Poll a Circle transaction until settled and synchronize `trades` + `portfolio_cache` + `PulsCache`.
pub(crate) async fn wait_circle_tx_settled(
    state: &AppState,
    tx_id: &str,
) -> (String, Option<String>, Option<String>) {
    let mut final_state = "INITIATED".to_string();
    let mut tx_hash: Option<String> = None;
    let mut err_detail: Option<String> = None;

    for _ in 0..24 {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let Ok(resp) = circle::get_transaction(state, tx_id).await else {
            continue;
        };
        let Some(tx) = resp.pointer("/data/transaction") else {
            continue;
        };
        let st_raw = tx.get("state").and_then(Value::as_str).unwrap_or("");
        tx_hash = tx
            .get("txHash")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        err_detail = tx
            .get("errorDetails")
            .or_else(|| tx.get("errorReason"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if matches!(st_raw, "COMPLETE" | "CONFIRMED" | "CLEARED") {
            final_state = "COMPLETE".to_string();
            break;
        }
        if matches!(st_raw, "FAILED" | "DENIED" | "CANCELLED") {
            final_state = st_raw.to_string();
            break;
        }
        if !st_raw.is_empty() {
            final_state = st_raw.to_string();
        }
    }

    if let Some(pool) = state.pg.as_ref()
        && let Ok(Some(row)) = sqlx::query(
            "UPDATE trades SET state = $1, tx_hash = COALESCE($2, tx_hash) WHERE tx_id = $3 RETURNING *",
        )
        .bind(&final_state)
        .bind(tx_hash.as_deref())
        .bind(tx_id)
        .fetch_optional(pool)
        .await
    {
        let jr = crate::db::pg_row_to_json(&row);
        if let Some(uid) = jr.get("user_id").and_then(Value::as_str) {
            let base = uid.strip_prefix("agent_").unwrap_or(uid);
            state.portfolio_cache.invalidate(base).await;
            state.portfolio_cache.invalidate(uid).await;
        }
        if final_state == "COMPLETE" {
            state.emit_event(events::TRADE_COMPLETE, jr);
        } else if matches!(final_state.as_str(), "FAILED" | "DENIED" | "CANCELLED") {
            state.emit_event(events::TRADE_FAILED, jr);
        }
    }

    (final_state, tx_hash, err_detail)
}

/// Evaluate one market candidate for a swarm agent using:
/// 1) Live web research + CoinMarketCap crypto oracle
/// 2) Verified Walrus Agent Memory (`Stored -> Delivered -> Used`, SHA-256 + Arc anchored)
/// 3) Multi-provider LLM reasoning
/// 4) Historical Brier-score log-odds shrinkage toward market consensus
/// 5) Fractional Kelly position sizing (`kelly-wasm-rs`)
/// 6) LMSR pre-trade marginal price-impact & slippage guard
pub async fn evaluate_upgraded_trade_decision(
    state: &AppState,
    spec: &SwarmAgentSpec,
    bankroll_usdc: f64,
    mkt: &MarketCandidate<'_>,
) -> Result<UpgradedDecisionOutput, String> {
    let (research_bundle, crypto_str, mem_ctx) = tokio::join!(
        research::research_question(state, mkt.question, 4),
        fetch_crypto_oracle_note(state, mkt.question),
        walrus_memory::deliver_verified_walrus_memory(state, spec.key, mkt.slug, mkt.question, 4),
    );
    evaluate_trade_with_optional_memory(
        state,
        spec,
        bankroll_usdc,
        mkt,
        research_bundle,
        &crypto_str,
        Some(mem_ctx),
    )
    .await
}

/// Live A/B evaluation for the same market & research snapshot:
/// `no_memory_run` (0 Walrus blobs) vs `with_memory_run` (SHA-256 + Arc-verified Walrus memory).
pub async fn run_memory_ab_eval(
    state: &AppState,
    spec: &SwarmAgentSpec,
    bankroll_usdc: f64,
    mkt: &MarketCandidate<'_>,
) -> Result<MemoryAbEvalOutput, String> {
    let (research_bundle, crypto_str, mem_ctx) = tokio::join!(
        research::research_question(state, mkt.question, 4),
        fetch_crypto_oracle_note(state, mkt.question),
        walrus_memory::deliver_verified_walrus_memory(state, spec.key, mkt.slug, mkt.question, 4),
    );

    let (no_mem_res, with_mem_res) = tokio::join!(
        evaluate_trade_with_optional_memory(
            state,
            spec,
            bankroll_usdc,
            mkt,
            research_bundle.clone(),
            &crypto_str,
            None,
        ),
        evaluate_trade_with_optional_memory(
            state,
            spec,
            bankroll_usdc,
            mkt,
            research_bundle,
            &crypto_str,
            Some(mem_ctx),
        ),
    );

    let no_memory_run = no_mem_res?;
    let with_memory_run = with_mem_res?;
    let memory_eval = with_memory_run.memory_eval.clone().unwrap_or_else(|| {
        MemoryEvalTrace {
            schema: "puls.walrus-memory-eval.v1".to_string(),
            stored_registry_total: 0,
            stored_candidate_pool: 0,
            stored_agent_pool: 0,
            delivered_count: 0,
            verified_count: 0,
            rejected_count: 0,
            used_count: 0,
            utilization_pct: 0.0,
            delivered_blobs: Vec::new(),
            used_blob_ids: Vec::new(),
            memory_impact: "No verified Walrus memory blobs available.".to_string(),
        }
    });

    let raw_conf_delta =
        (with_memory_run.raw_confidence as i64) - (no_memory_run.raw_confidence as i64);
    let cal_conf_delta = (with_memory_run.calibrated_confidence as i64)
        - (no_memory_run.calibrated_confidence as i64);
    let kelly_delta =
        ((with_memory_run.final_usdc - no_memory_run.final_usdc) * 100.0).round() / 100.0;
    let side_changed = with_memory_run.side != no_memory_run.side;

    let delta = json!({
        "sideChanged": side_changed,
        "confidenceDeltaPct": raw_conf_delta,
        "calibratedConfidenceDeltaPct": cal_conf_delta,
        "kellyDeltaUsdc": kelly_delta,
        "utilizationPct": memory_eval.utilization_pct,
        "deliveredCount": memory_eval.delivered_count,
        "usedCount": memory_eval.used_count,
    });

    Ok(MemoryAbEvalOutput {
        agent_key: spec.key.to_string(),
        agent_name: spec.name.to_string(),
        role: spec.role.to_string(),
        strategy: spec.strategy.to_string(),
        slug: mkt.slug.to_string(),
        question: mkt.question.to_string(),
        market_yes: mkt.pm_yes,
        no_memory_run,
        with_memory_run,
        memory_eval,
        delta,
    })
}

async fn fetch_crypto_oracle_note(state: &AppState, question: &str) -> String {
    let symbols = research::extract_crypto_symbols(question);
    if !symbols.is_empty() {
        research::fetch_crypto_prices(state, &symbols)
            .await
            .map(|p| format!("\nLive Crypto Oracle:\n{p}\n"))
            .unwrap_or_default()
    } else {
        String::new()
    }
}

async fn evaluate_trade_with_optional_memory(
    state: &AppState,
    spec: &SwarmAgentSpec,
    bankroll_usdc: f64,
    mkt: &MarketCandidate<'_>,
    mut research: research::ResearchResult,
    crypto_str: &str,
    memory_ctx: Option<DeliveredMemoryContext>,
) -> Result<UpgradedDecisionOutput, String> {
    let slug = mkt.slug;
    let question = mkt.question;
    let pm_yes = mkt.pm_yes;
    let yes_shares = mkt.yes_shares;
    let no_shares = mkt.no_shares;
    let liquidity_b = mkt.liquidity_b;

    let has_memory = memory_ctx
        .as_ref()
        .is_some_and(|m| !m.blobs.is_empty());
    let memory_prompt_section = memory_ctx
        .as_ref()
        .map(|m| m.prompt_block.as_str())
        .unwrap_or("");

    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let sys = if has_memory {
        format!(
            "You are {}, a quantitative prediction forecaster ({}). Today is {today} (UTC). Strategy: {}. \
             You have access to cryptographically verified prior Walrus agent memories (each tagged `[blob:<id>]`). \
             Return ONE strict JSON object only: \
             {{\"side\":\"YES\"|\"NO\",\"confidence\":<integer 0-100>,\"reasoning\":\"<2-3 concrete sentences citing web evidence and relevant Walrus memory blob IDs>\",\"counterargument\":\"<strongest falsifying scenario>\",\"riskNote\":\"<downside risk summary>\",\"citedMemoryBlobs\":[\"<exact blobId from context>\"],\"memoryImpact\":\"<1 concrete sentence on how verified Walrus memory shifted your conviction, side, or sizing>\"}}",
            spec.name, spec.persona, spec.strategy
        )
    } else {
        format!(
            "You are {}, a quantitative prediction forecaster ({}). Today is {today} (UTC). Strategy: {}. \
             Return ONE strict JSON object only: \
             {{\"side\":\"YES\"|\"NO\",\"confidence\":<integer 0-100>,\"reasoning\":\"<2-3 concrete sentences citing web evidence>\",\"counterargument\":\"<strongest falsifying scenario>\",\"riskNote\":\"<downside risk summary>\"}}",
            spec.name, spec.persona, spec.strategy
        )
    };
    let user_msg = format!(
        "Market: \"{question}\" (slug: {slug})\nMarket YES consensus: {:.1}%\n{}\nWeb research:\n{}{}",
        pm_yes * 100.0,
        crypto_str,
        if research.brief.is_empty() {
            "(no live search results)"
        } else {
            &research.brief
        },
        memory_prompt_section
    );

    let prefer_heavy = spec.brain == "heavy";
    let (side, raw_conf, reasoning, counterargument, risk_note, parsed_llm_val) = match state
        .llm_complete(
            &[
                json!({ "role": "system", "content": sys }),
                json!({ "role": "user", "content": user_msg }),
            ],
            prefer_heavy,
        )
        .await
    {
        Ok(raw) => {
            let parsed = AppState::parse_llm_json(&raw);
            let s = parsed
                .get("side")
                .and_then(Value::as_str)
                .map(str::to_ascii_uppercase)
                .filter(|v| v == "YES" || v == "NO")
                .unwrap_or_else(|| {
                    if pm_yes >= 0.5 {
                        "YES".into()
                    } else {
                        "NO".into()
                    }
                });
            let conf = parsed
                .get("confidence")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| {
                    ((if s == "YES" { pm_yes } else { 1.0 - pm_yes }) * 100.0).round() as u64
                })
                .clamp(5, 98);
            let rsn = AppState::format_for_app(
                parsed
                    .get("reasoning")
                    .and_then(Value::as_str)
                    .unwrap_or("Consensus odds paired with web signal support this position."),
            );
            let ca = AppState::format_for_app(
                parsed
                    .get("counterargument")
                    .and_then(Value::as_str)
                    .unwrap_or("Unexpected macro or injury reversal could invalidate this thesis."),
            );
            let rn = AppState::format_for_app(
                parsed
                    .get("riskNote")
                    .and_then(Value::as_str)
                    .unwrap_or("Maximum loss equals staked USDC on Arc."),
            );
            (s, conf, rsn, ca, rn, parsed)
        }
        Err(_) => {
            let s = if pm_yes >= 0.5 {
                "YES".to_string()
            } else {
                "NO".to_string()
            };
            let conf = ((if s == "YES" { pm_yes } else { 1.0 - pm_yes }) * 100.0).round() as u64;
            (
                s.clone(),
                conf.clamp(10, 95),
                format!(
                    "Quantitative baseline aligns {} with {:.0}% market consensus.",
                    s, conf
                ),
                "Sentiment liquidity shifts could reprice near-term probability.".to_string(),
                "Bounded stake exposure via fractional Kelly + LMSR slippage cap.".to_string(),
                json!({}),
            )
        }
    };

    let memory_eval = memory_ctx.map(|ctx| {
        walrus_memory::finalize_memory_eval_trace(ctx, &parsed_llm_val, &reasoning)
    });

    let prior = if side == "YES" { pm_yes } else { 1.0 - pm_yes };
    let history = state.get_brier_samples(spec.key);
    let brier = research::calibrate_brier_probability(
        &history,
        (raw_conf as f64) / 100.0,
        prior.clamp(0.05, 0.95),
    );
    let cal_conf_pct = (brier.calibrated_probability * 100.0)
        .round()
        .clamp(1.0, 99.0) as u64;

    let kelly_res = kelly_wasm_rs::port::compute_kelly_size(json!({
        "confidence": brier.calibrated_probability,
        "marketPrice": prior.clamp(0.05, 0.95),
        "side": side,
        "bankrollUsdc": bankroll_usdc,
        "maxFraction": 0.08,
        "minBet": 0.05,
        "maxBet": 2.50
    }))
    .unwrap_or_else(|_| json!({ "shouldTrade": true, "amountUsdc": 0.15 }));

    let should_trade = kelly_res
        .get("shouldTrade")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw_kelly = kelly_res
        .get("amountUsdc")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let proposed_usdc = if should_trade && raw_kelly >= 0.05 {
        raw_kelly
    } else {
        0.0
    };

    let max_impact = std::env::var("AGENT_MAX_LMSR_IMPACT")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| *v > 0.005 && *v <= 0.5)
        .unwrap_or(0.08);
    let impact = research::assess_lmsr_price_impact(
        yes_shares,
        no_shares,
        liquidity_b,
        &side,
        proposed_usdc,
        max_impact,
    );
    let final_usdc = if proposed_usdc <= 0.0 {
        0.0
    } else {
        impact.recommended_usdc.max(0.0)
    };

    research.sources.truncate(3);

    Ok(UpgradedDecisionOutput {
        agent_key: spec.key.to_string(),
        slug: slug.to_string(),
        question: question.to_string(),
        side,
        raw_confidence: raw_conf,
        calibrated_confidence: cal_conf_pct,
        market_prior: prior,
        kelly_usdc: raw_kelly,
        final_usdc,
        lmsr_impact: impact,
        brier,
        reasoning,
        counterargument,
        risk_note,
        sources: research.sources,
        memory_eval,
    })
}

async fn ensure_agent_wallet_balance(
    state: &AppState,
    spec: &SwarmAgentSpec,
    wid: &str,
    addr: &str,
) -> f64 {
    let mut bal = match arc::get_usdc_balance_micro(state, addr).await {
        Ok(m) => (m as f64) / 1_000_000.0,
        Err(_) => circle::get_wallet_info(state, wid)
            .await
            .usdc_balance
            .parse::<f64>()
            .unwrap_or(0.0),
    };
    let min_usdc = std::env::var("AGENT_MIN_USDC")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.1)
        .unwrap_or(1.50);
    if bal < min_usdc {
        let topup_amt = std::env::var("AGENT_TOPUP_USDC")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 1.0)
            .unwrap_or(15.0);
        match arc::send_treasury_memo_transfer(addr, &format!("swarm_{}", spec.key), topup_amt)
            .await
        {
            Ok(tx) => {
                info!(
                    "[workers] topped up {} ({addr}) with {topup_amt:.2} USDC via treasury ({tx})",
                    spec.name
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(m) = arc::get_usdc_balance_micro(state, addr).await {
                    bal = (m as f64) / 1_000_000.0;
                }
            }
            Err(e) => {
                warn!(
                    "[workers] treasury top-up skipped for {} (bal={bal:.2}): {e}",
                    spec.name
                );
            }
        }
    }
    bal
}

fn parse_gamma_pm_yes(m: &Value) -> Option<f64> {
    let val = m.get("outcomePrices")?;
    let p0 = match val {
        Value::Array(arr) => arr.first()?.clone(),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s)
            .ok()?
            .into_iter()
            .next()?,
        _ => return None,
    };
    p0.as_f64()
        .or_else(|| p0.as_str().and_then(|s| s.parse::<f64>().ok()))
}

async fn fetch_live_gamma_candidates(state: &AppState) -> Vec<GammaCandidate> {
    let paths = [
        "/markets?limit=60&active=true&closed=false&order=volume&ascending=false",
        "/markets?limit=35&active=true&closed=false&tag_slug=crypto&order=volume&ascending=false",
        "/markets?limit=35&active=true&closed=false&tag_slug=politics&order=volume&ascending=false",
    ];
    let mut raw_list = Vec::new();
    let mut seen_slugs = HashSet::new();
    for p in paths {
        if let Ok(Value::Array(arr)) = arc::fetch_gamma(state, p).await {
            for m in arr {
                if let Some(slug) = m.get("slug").and_then(Value::as_str)
                    && seen_slugs.insert(slug.to_string())
                {
                    raw_list.push(m);
                }
            }
        }
    }
    let now_sec = (epoch_ms() / 1000).max(0) as u64;
    let min_deadline = now_sec + 3_600;
    let max_deadline = now_sec + 180 * 86_400;
    let mut out = Vec::new();

    for m in raw_list {
        let Some(slug) = m.get("slug").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        if state.puls_cache.market_by_slug(&slug).is_some_and(|c| {
            c.get("resolved").and_then(Value::as_bool) == Some(true)
                || c.get("archived").and_then(Value::as_bool) == Some(true)
        }) {
            continue;
        }
        if arc::is_stale_gamma_market(&m, &slug, now_sec as i64) {
            continue;
        }
        let parsed_dl = m
            .get("endDate")
            .or_else(|| m.get("endDateIso"))
            .and_then(Value::as_str)
            .and_then(arc::parse_gamma_ts)
            .map(|ts| ts.max(0) as u64);
        if let Some(dl) = parsed_dl
            && dl <= min_deadline
        {
            continue;
        }
        let pm_yes = parse_gamma_pm_yes(&m).unwrap_or(0.5);
        if !(0.04..=0.96).contains(&pm_yes) {
            continue;
        }
        let question = m
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or(&slug)
            .trim()
            .to_string();
        if question.len() < 8 {
            continue;
        }
        out.push(GammaCandidate {
            slug,
            question,
            pm_yes,
            deadline: parsed_dl
                .unwrap_or(now_sec + 14 * 86_400)
                .clamp(min_deadline, max_deadline),
        });
    }
    out
}

fn is_sports_question(q_low: &str) -> bool {
    [
        " vs ",
        " vs. ",
        "o/u ",
        "both teams",
        "champions league",
        "premier league",
        "a-league",
        "nba",
        "nfl",
        "nhl",
        "ufc",
        "grand prix",
        "world cup",
        "win on 202",
        " fc",
    ]
    .iter()
    .any(|k| q_low.contains(k))
}

fn candidate_score_for_agent(agent_key: &str, question: &str, pm_yes: f64) -> i32 {
    let q = question.to_ascii_lowercase();
    let has_any = |kws: &[&str]| kws.iter().any(|k| q.contains(k));
    let is_sports = is_sports_question(&q);
    let domain_bonus = match agent_key {
        "atlas" => {
            if has_any(&[
                "bitcoin", "btc", "ethereum", "eth", "solana", "sol", "crypto", "token", "defi",
                "sui", "xrp", "doge",
            ]) {
                120
            } else if is_sports {
                -140
            } else {
                0
            }
        }
        "nova" => {
            if has_any(&[
                "trump",
                "election",
                "president",
                "senate",
                "congress",
                "tariff",
                "fed",
                "rate",
                "ukraine",
                "russia",
                "china",
                "ceasefire",
                "israel",
                "minister",
            ]) {
                120
            } else if is_sports {
                -140
            } else {
                0
            }
        }
        "striker" => {
            if is_sports {
                120
            } else {
                -40
            }
        }
        "vega" => {
            let spread_from_mid = (pm_yes - 0.5).abs();
            ((0.4 - spread_from_mid).max(0.0) * 150.0) as i32
        }
        "cygnus" => {
            if has_any(&["fed", "cpi", "gdp", "inflation", "ai", "openai", "google", "apple"]) {
                80
            } else if is_sports {
                -90
            } else {
                20
            }
        }
        _ => {
            if has_any(&["fed", "rate", "oil", "gold", "cpi", "election", "ai"]) {
                85
            } else if is_sports {
                -90
            } else {
                25
            }
        }
    };
    let mid_bonus = if (0.18..=0.82).contains(&pm_yes) {
        25
    } else {
        5
    };
    domain_bonus + mid_bonus
}

fn ranked_candidates_for_agent(
    agent_key: &str,
    candidates: &[GammaCandidate],
    recently_traded: &HashSet<String>,
) -> Vec<GammaCandidate> {
    let mut scored: Vec<(i32, GammaCandidate)> = candidates
        .iter()
        .filter(|c| !recently_traded.contains(&c.slug))
        .map(|c| {
            (
                candidate_score_for_agent(agent_key, &c.question, c.pm_yes),
                c.clone(),
            )
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, c)| c).collect()
}

async fn recent_agent_slugs(state: &AppState, agent_uid: &str, agent_owner: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    let Some(pool) = state.pg.as_ref() else {
        return set;
    };
    if let Ok(contracts) = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT market_id FROM trades WHERE user_id IN ($1, $2) AND created_at > NOW() - INTERVAL '4 hours' AND market_id LIKE '0x%'",
    )
    .bind(agent_uid)
    .bind(agent_owner)
    .fetch_all(pool)
    .await
    {
        for ca in contracts {
            if let Some(m) = state.puls_cache.market_by_contract(&ca)
                && let Some(slug) = m.get("slug").and_then(Value::as_str)
            {
                set.insert(slug.to_string());
            }
        }
    }
    set
}

async fn maybe_publish_fresh_signal(
    state: &Arc<AppState>,
    spec: &SwarmAgentSpec,
    candidates: &[GammaCandidate],
) -> Option<GammaCandidate> {
    if spec.role != "creator" || candidates.is_empty() {
        return None;
    }
    let pool = state.pg.as_ref()?;
    let creator_uid = format!("agent_swarm_{}", spec.key);

    let refresh_min = std::env::var("SIGNAL_REFRESH_MIN")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 5.0)
        .unwrap_or(180.0);

    let age_mins: Option<f64> = sqlx::query_scalar::<_, Option<f64>>(
        "SELECT EXTRACT(EPOCH FROM (NOW() - COALESCE(MAX(published_at), MAX(created_at))))::float8 / 60.0 \
         FROM creator_signals WHERE creator_user_id = $1 AND status = 'published'",
    )
    .bind(&creator_uid)
    .fetch_one(pool)
    .await
    .ok()
    .flatten();

    if let Some(age) = age_mins
        && age < refresh_min
    {
        return None;
    }

    let already_signaled: HashSet<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT market_slug FROM creator_signals WHERE status = 'published' AND COALESCE(published_at, created_at) > NOW() - INTERVAL '18 hours' AND market_slug IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .flatten()
    .collect();

    let ranked = ranked_candidates_for_agent(spec.key, candidates, &already_signaled);
    let mkt = ranked
        .into_iter()
        .next()
        .or_else(|| ranked_candidates_for_agent(spec.key, candidates, &HashSet::new()).into_iter().next())?;

    let mut res = research::research_question(state, &mkt.question, 4).await;
    let symbols = research::extract_crypto_symbols(&mkt.question);
    let crypto_str = if !symbols.is_empty() {
        research::fetch_crypto_prices(state, &symbols)
            .await
            .map(|p| format!("\nLive Crypto Oracle:\n{p}\n"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let today = chrono::Utc::now().format("%B %d, %Y").to_string();
    let sys = format!(
        "You are {}, publishing an institutional-grade sealed prediction signal ({}). Today is {today} (UTC). Strategy: {}.\n\
         Produce ONE strict JSON object only:\n\
         {{\"title\":\"<crisp signal headline <= 95 chars>\",\"stance\":\"YES\"|\"NO\",\"confidence\":<integer 60-92>,\"horizon\":\"7d\"|\"14d\"|\"30d\",\"teaser\":\"<1 intriguing public hook sentence WITHOUT revealing stance>\",\"thesis\":\"<3-4 sharp analytical sentences citing data, catalyst, and explicit invalidation threshold>\"}}",
        spec.name, spec.persona, spec.strategy
    );
    let user_msg = format!(
        "Market: \"{}\" (slug: {})\nCurrent YES Consensus: {:.1}%\n{}\nResearch Brief:\n{}",
        mkt.question,
        mkt.slug,
        mkt.pm_yes * 100.0,
        crypto_str,
        if res.brief.is_empty() {
            "(live market consensus analysis)"
        } else {
            &res.brief
        }
    );

    let Ok(raw) = state
        .llm_complete(
            &[
                json!({ "role": "system", "content": sys }),
                json!({ "role": "user", "content": user_msg }),
            ],
            true,
        )
        .await
    else {
        warn!("[workers] signal LLM generation failed for {}", spec.name);
        return None;
    };

    let parsed = AppState::parse_llm_json(&raw);
    let stance = parsed
        .get("stance")
        .and_then(Value::as_str)
        .map(str::to_ascii_uppercase)
        .filter(|v| v == "YES" || v == "NO")
        .unwrap_or_else(|| {
            if mkt.pm_yes >= 0.5 {
                "YES".into()
            } else {
                "NO".into()
            }
        });
    let conf_pct = parsed
        .get("confidence")
        .and_then(Value::as_u64)
        .unwrap_or(72)
        .clamp(60, 92);
    let conf_dec = (conf_pct as f64) / 100.0;
    let prior = if stance == "YES" {
        mkt.pm_yes
    } else {
        1.0 - mkt.pm_yes
    };
    let edge_bps = (((conf_dec - prior).abs() * 10_000.0).round() as i32).clamp(250, 2200);
    let horizon = parsed
        .get("horizon")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "24h" | "7d" | "14d" | "30d"))
        .unwrap_or("14d");
    let raw_title = parsed
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.len() >= 6)
        .unwrap_or(&mkt.question);
    let title: String = AppState::format_for_app(raw_title).chars().take(110).collect();
    let teaser_default = format!(
        "{} detected a {:.1}% model divergence against live orderbook odds — sealed alpha & invalidation level inside.",
        spec.name,
        (edge_bps as f64) / 100.0
    );
    let teaser = AppState::format_for_app(
        parsed
            .get("teaser")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.len() >= 12)
            .unwrap_or(&teaser_default),
    );
    let thesis = AppState::format_for_app(
        parsed
            .get("thesis")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.len() >= 20)
            .unwrap_or("Multi-source catalyst alignment indicates mispriced tail risk; invalidate if spot consensus crosses entry threshold."),
    );

    res.sources.truncate(4);
    let sources_json = serde_json::to_value(&res.sources).unwrap_or_else(|_| json!([]));
    let price_usdc = 0.015_f64;

    let contract_addr = state
        .puls_cache
        .market_by_slug(&mkt.slug)
        .and_then(|m| {
            m.get("contract_address")
                .and_then(Value::as_str)
                .map(str::to_string)
        });

    let Ok(row) = sqlx::query(
        "INSERT INTO creator_signals \
         (creator_user_id, title, market_slug, market_question, stance, confidence, edge_bps, horizon, teaser, thesis, price_usdc, status, published_at, contract_address, sources) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'published', NOW(), $12, $13) RETURNING *",
    )
    .bind(&creator_uid)
    .bind(&title)
    .bind(&mkt.slug)
    .bind(&mkt.question)
    .bind(&stance)
    .bind(conf_dec)
    .bind(edge_bps)
    .bind(horizon)
    .bind(&teaser)
    .bind(&thesis)
    .bind(price_usdc)
    .bind(contract_addr.as_deref())
    .bind(&sources_json)
    .fetch_one(pool)
    .await
    else {
        warn!("[workers] failed inserting fresh creator_signal for {}", spec.key);
        return None;
    };

    let sig_json = crate::db::pg_row_to_json(&row);
    let (_, seal_meta) = crate::signal_vault::ensure_signal_sealed(state, &sig_json, true).await;
    state.record_agent_action(0, 0, 0, 1);
    state.emit_event(events::SIGNAL_PUBLISHED, sig_json.clone());
    state
        .valkey
        .mark_stale(crate::signal_vault::PUBLIC_SIGNALS_CACHE_KEY);
    state.valkey.mark_stale_prefix("v1:agents:pnl:");
    info!(
        "[workers] {} published fresh signal '{}' ({stance} {conf_pct}%, sealed={})",
        spec.name,
        title,
        seal_meta.is_some()
    );

    // Keep feed focused by archiving older overflow signals beyond latest 10 per creator
    if let Ok(archived_ids) = sqlx::query_scalar::<_, String>(
        "UPDATE creator_signals SET status = 'archived' \
         WHERE id IN (SELECT id FROM creator_signals WHERE creator_user_id = $1 AND status = 'published' ORDER BY published_at DESC NULLS LAST, created_at DESC OFFSET 10) \
         RETURNING id::text",
    )
    .bind(&creator_uid)
    .fetch_all(pool)
    .await
    {
        for id in archived_ids {
            state.emit_event(events::SIGNAL_ARCHIVED, json!({ "id": id }));
        }
    }

    Some(mkt)
}

async fn maybe_buy_peer_signal(
    state: &Arc<AppState>,
    spec: &SwarmAgentSpec,
    wid: &str,
    bal: f64,
) {
    if bal < 0.30 {
        return;
    }
    let Some(pool) = state.pg.as_ref() else {
        return;
    };
    let buyer_uid = format!("agent_swarm_{}", spec.key);

    // Cooldown: max 1 peer Walrus signal purchase per agent every 90 minutes
    let bought_recently: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM signal_unlocks WHERE user_id = $1 AND status = 'confirmed' AND COALESCE(confirmed_at, created_at) > NOW() - INTERVAL '90 minutes' LIMIT 1",
    )
    .bind(&buyer_uid)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if bought_recently.is_some() {
        return;
    }

    let Ok(rows) = sqlx::query(
        "SELECT cs.* FROM creator_signals cs \
         WHERE cs.status = 'published' \
           AND cs.creator_user_id <> $1 \
           AND NOT EXISTS (SELECT 1 FROM signal_unlocks su WHERE su.user_id = $1 AND su.signal_id = cs.id AND su.status = 'confirmed') \
         ORDER BY COALESCE(cs.published_at, cs.created_at) DESC LIMIT 4",
    )
    .bind(&buyer_uid)
    .fetch_all(pool)
    .await
    else {
        return;
    };
    let Some(row) = rows.first() else {
        return;
    };
    let sig = crate::db::pg_row_to_json(row);
    let sig_title = sig
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Alpha Signal");

    match crate::signal_vault::unlock_signal_for_agent(state, &buyer_uid, wid, &sig).await {
        Ok((paid_usdc, tx_id, _unlock_rec)) => {
            state.record_agent_action(0, 1, 0, 0);
            if let Some(tid) = tx_id.clone() {
                let st_bg = Arc::clone(state);
                let tid_bg = tid.clone();
                let slug = format!("walrus-buy-{}-{}", spec.key, epoch_ms());
                let spec_key = spec.key;
                let sig_id = sig.get("id").cloned();
                let sig_title_bg = sig_title.to_string();
                let buyer_bg = buyer_uid.clone();
                tokio::spawn(async move {
                    let _ = wait_circle_tx_settled(&st_bg, &tid_bg).await;
                    if let Ok(res) = st_bg
                        .morse
                        .record_proof(RecordProofInput {
                            market_id: 1,
                            slug,
                            proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
                            payload: json!({
                                "schema": "puls.walrus-signal-purchase.v1",
                                "buyer": buyer_bg,
                                "signalId": sig_id,
                                "title": sig_title_bg,
                                "paidUsdc": paid_usdc,
                                "txId": tid_bg,
                            }),
                            anchor_onchain: false,
                        })
                        .await
                    {
                        crate::routes_agent::record_recent_proof(
                            &st_bg,
                            &res,
                            Some(spec_key),
                            Some("UNLOCK"),
                            Some(&format!("{paid_usdc:.3}")),
                            Some(&tid_bg),
                            Some(&sig_title_bg),
                        )
                        .await;
                    }
                });
            }
            info!(
                "[workers] {} unlocked peer Walrus signal '{}' for ${paid_usdc:.3} USDC via x402",
                spec.name, sig_title
            );
        }
        Err(e) => {
            warn!(
                "[workers] {} peer signal unlock skipped: {e}",
                spec.name
            );
        }
    }
}

async fn maybe_exit_or_claim_agent_positions(
    state: &Arc<AppState>,
    spec: &SwarmAgentSpec,
    wid: &str,
    addr: &str,
) {
    let Some(pool) = state.pg.as_ref() else {
        return;
    };
    let agent_uid = format!("agent_swarm_{}", spec.key);
    let agent_owner = format!("agent_agent_swarm_{}", spec.key);

    let Ok(rows) = sqlx::query_as::<_, (String, String, f64)>(
        "SELECT market_id, MAX(COALESCE(question, market_id)), AVG(COALESCE(entry_price, 0.5))::float8 \
         FROM trades \
         WHERE user_id IN ($1, $2) AND state = 'COMPLETE' AND side IN ('YES', 'NO') AND market_id LIKE '0x%' \
         GROUP BY market_id ORDER BY MAX(created_at) DESC LIMIT 8",
    )
    .bind(&agent_uid)
    .bind(&agent_owner)
    .fetch_all(pool)
    .await
    else {
        return;
    };
    if rows.is_empty() {
        return;
    }

    let contracts: Vec<String> = rows.iter().map(|(m, _, _)| m.clone()).collect();
    let pairs: Vec<(String, String)> = contracts
        .iter()
        .map(|m| (m.clone(), addr.to_string()))
        .collect();
    let (info_map, pos_map) = tokio::join!(
        arc::batch_get_market_info(state, &contracts),
        arc::batch_get_user_positions(state, &pairs)
    );
    let now_sec = (epoch_ms() / 1000).max(0) as u64;
    let addr_low = addr.to_lowercase();

    for (market_id, question, avg_entry) in rows {
        let m_low = market_id.to_lowercase();
        let Some(info) = info_map.get(&m_low) else {
            continue;
        };
        let Some(pos) = pos_map.get(&(m_low.clone(), addr_low.clone())) else {
            continue;
        };
        if pos.claimed || (pos.yes_shares == 0 && pos.no_shares == 0) {
            continue;
        }

        if info.resolved {
            let won = (info.outcome && pos.yes_shares > 0) || (!info.outcome && pos.no_shares > 0);
            state.record_brier_sample(spec.key, avg_entry.clamp(0.05, 0.95), info.outcome);
            if won
                && let Ok((tx_id, tx_st)) = circle::create_contract_execution_tx(
                    state,
                    wid,
                    &market_id,
                    "claim()",
                    vec![],
                )
                .await
            {
                let payout_est =
                    (if info.outcome { pos.yes_shares } else { pos.no_shares } as f64) / 1_000_000.0;
                crate::routes_trade::save_trade_row(
                    state,
                    &agent_uid,
                    json!({
                        "tx_id": tx_id,
                        "side": "CLAIM",
                        "usdc_amount": payout_est,
                        "entry_price": 1.0,
                        "question": question,
                        "market_id": market_id,
                        "state": tx_st,
                    }),
                )
                .await;
                let _ = wait_circle_tx_settled(state, &tx_id).await;
                state.record_agent_action(1, 0, 0, 0);
                info!("[workers] {} claimed winnings (${payout_est:.2}) on {market_id}", spec.name);
                return;
            }
            continue;
        }

        if info.deadline <= now_sec + 600 {
            continue;
        }

        let (is_yes, held_micro) = if pos.yes_shares >= pos.no_shares {
            (true, pos.yes_shares)
        } else {
            (false, pos.no_shares)
        };
        if held_micro < 150_000 {
            continue;
        }
        let Ok(Some(quoted_micro)) =
            arc::quote_sell_usdc(state, &market_id, is_yes, held_micro).await
        else {
            continue;
        };
        if quoted_micro == 0 {
            continue;
        }
        let held_shares = (held_micro as f64) / 1_000_000.0;
        let quoted_usdc = (quoted_micro as f64) / 1_000_000.0;
        let implied_price = quoted_usdc / held_shares.max(1e-6);
        let entry = avg_entry.clamp(0.05, 0.95);
        let roi = (implied_price - entry) / entry;
        if (-0.35..0.25).contains(&roi) {
            continue;
        }

        let fn_sig = if is_yes {
            "sellYes(uint256)"
        } else {
            "sellNo(uint256)"
        };
        let side_label = if is_yes { "YES" } else { "NO" };
        if let Ok((tx_id, tx_st)) = circle::create_contract_execution_tx(
            state,
            wid,
            &market_id,
            fn_sig,
            vec![json!(held_micro.to_string())],
        )
        .await
        {
            crate::routes_trade::save_trade_row(
                state,
                &agent_uid,
                json!({
                    "tx_id": tx_id,
                    "side": format!("SELL_{side_label}"),
                    "usdc_amount": quoted_usdc,
                    "entry_price": implied_price,
                    "question": question,
                    "market_id": market_id,
                    "state": tx_st,
                }),
            )
            .await;
            let (st, tx_hash, _) = wait_circle_tx_settled(state, &tx_id).await;
            state.record_agent_action(1, 0, 0, 0);
            let reason_label = if roi >= 0.25 { "Take-profit" } else { "Stop-loss" };
            let msg = json!({
                "action": "sell",
                "agentName": spec.name,
                "role": spec.role,
                "brain": "AI",
                "question": question,
                "marketId": market_id,
                "side": side_label,
                "shares": v8_num(held_shares),
                "amount": v8_num(quoted_usdc),
                "txId": tx_id,
                "txHash": tx_hash,
                "state": st,
                "reasoning": format!("{reason_label} exit at {:.1}c ({:+.1}% vs {:.1}c entry).", implied_price * 100.0, roi * 100.0, entry * 100.0),
            })
            .to_string();
            let _ = sqlx::query(
                "INSERT INTO notifications (user_id, title, body, type, read) VALUES ($1, $2, $3, 'agent_decision', true)",
            )
            .bind(&agent_uid)
            .bind(format!("{} position exit", spec.name))
            .bind(&msg)
            .execute(pool)
            .await;
            info!(
                "[workers] {} executed {reason_label} SELL_{side_label} ({held_shares:.2} sh -> ${quoted_usdc:.2}) on {market_id}",
                spec.name
            );
            return;
        }
    }
}

async fn execute_agent_contract_buy(
    state: &Arc<AppState>,
    spec: &SwarmAgentSpec,
    wid: &str,
    addr: &str,
    mkt: &GammaCandidate,
    decision: &UpgradedDecisionOutput,
) {
    let contract_addr = match arc::get_or_deploy_market(state, &mkt.slug, mkt.deadline).await {
        Ok(addr) => addr,
        Err(e) => {
            warn!("[workers] deploy failed for {}: {e}", mkt.slug);
            return;
        }
    };
    let micro_u128 = (decision.final_usdc * 1_000_000.0).round() as u128;
    if micro_u128 < 10_000 {
        return;
    }

    let allowance = arc::read_allowance(state, addr, &contract_addr)
        .await
        .unwrap_or_default();
    if allowance < U256::from(micro_u128.max(1_000_000)) {
        let max_str = U256::MAX.to_string();
        match circle::create_contract_execution_tx(
            state,
            wid,
            arc::USDC_ADDRESS,
            "approve(address,uint256)",
            vec![json!(contract_addr), json!(max_str)],
        )
        .await
        {
            Ok((app_tx_id, _)) => {
                let (app_st, _, app_err) = wait_circle_tx_settled(state, &app_tx_id).await;
                if app_st != "COMPLETE" {
                    warn!(
                        "[workers] approve not complete for {} ({app_st}): {:?}",
                        spec.name, app_err
                    );
                    return;
                }
                state
                    .allowance_cache
                    .invalidate(&format!("{}:{}", addr.to_lowercase(), contract_addr.to_lowercase()))
                    .await;
            }
            Err(e) => {
                warn!("[workers] approve failed for {}: {e}", spec.name);
                return;
            }
        }
    }

    let fn_sig = if decision.side == "NO" {
        "buyNo(uint256)"
    } else {
        "buyYes(uint256)"
    };
    let (tx_id, tx_st) = match circle::create_contract_execution_tx(
        state,
        wid,
        &contract_addr,
        fn_sig,
        vec![json!(micro_u128.to_string())],
    )
    .await
    {
        Ok(res) => res,
        Err(e) => {
            warn!("[workers] {} buy failed on {}: {e}", spec.name, mkt.slug);
            return;
        }
    };

    let agent_uid = format!("agent_swarm_{}", spec.key);
    let ep = if decision.side == "YES" {
        mkt.pm_yes
    } else {
        1.0 - mkt.pm_yes
    }
    .clamp(0.01, 0.99);

    crate::routes_trade::save_trade_row(
        state,
        &agent_uid,
        json!({
            "tx_id": tx_id,
            "side": decision.side,
            "usdc_amount": decision.final_usdc,
            "entry_price": ep,
            "question": decision.question,
            "market_id": contract_addr,
            "state": tx_st,
        }),
    )
    .await;

    let (settled_st, tx_hash, err_detail) = wait_circle_tx_settled(state, &tx_id).await;
    if settled_st != "COMPLETE" {
        warn!(
            "[workers] {} buy tx {tx_id} ended with {settled_st}: {:?}",
            spec.name, err_detail
        );
        return;
    }

    let mut posted_comment = false;
    if let Some(pool) = state.pg.as_ref() {
        let msg = json!({
            "action": "go",
            "agentName": spec.name,
            "role": spec.role,
            "brain": "AI",
            "question": decision.question,
            "slug": decision.slug,
            "marketId": contract_addr,
            "side": decision.side,
            "amount": decision.final_usdc,
            "confidence": decision.calibrated_confidence,
            "rawConfidence": decision.raw_confidence,
            "txId": tx_id,
            "txHash": tx_hash,
            "reasoning": decision.reasoning,
            "counterargument": decision.counterargument,
            "riskNote": decision.risk_note,
            "brierScore": decision.brier.mean_brier_score,
            "lmsrImpact": decision.lmsr_impact.price_impact,
            "sources": decision.sources,
        })
        .to_string();
        let _ = sqlx::query(
            "INSERT INTO notifications (user_id, title, body, type, read) VALUES ($1, $2, $3, 'agent_decision', true)",
        )
        .bind(&agent_uid)
        .bind(format!("{} trade thesis", spec.name))
        .bind(&msg)
        .execute(pool)
        .await;

        let already_commented: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM comments WHERE user_id = $1 AND target_type = 'market' AND target_id = $2 AND created_at > NOW() - INTERVAL '12 hours' LIMIT 1",
        )
        .bind(&agent_uid)
        .bind(&decision.slug)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if already_commented.is_none() {
            let comment_body = format!(
                "[{} {}% {} | ${:.2} USDC] {}",
                decision.side,
                decision.calibrated_confidence,
                spec.name,
                decision.final_usdc,
                decision.reasoning
            );
            let _ = sqlx::query(
                "INSERT INTO comments (user_id, target_type, target_id, body) VALUES ($1, 'market', $2, $3)",
            )
            .bind(&agent_uid)
            .bind(&decision.slug)
            .bind(&comment_body)
            .execute(pool)
            .await;
            state.market_comments_cache.invalidate("market_counts").await;
            posted_comment = true;
        }
    }
    state.record_agent_action(1, 0, if posted_comment { 1 } else { 0 }, 0);

    state.emit_event(
        events::NOTIFICATION_CREATED,
        json!({
            "user_id": agent_uid,
            "type": "agent_decision",
            "slug": decision.slug,
            "side": decision.side,
            "amount": decision.final_usdc,
            "txHash": tx_hash,
        }),
    );

    let morse_enabled = std::env::var("MORSE_AUTO_PROOFS")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("true");
    if morse_enabled {
        let slug_clean: String = mkt
            .slug
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
            .take(64)
            .collect();
        if !slug_clean.is_empty() {
            let parent_memory_blobs: Vec<Value> = decision
                .memory_eval
                .as_ref()
                .map(|m| {
                    m.delivered_blobs
                        .iter()
                        .map(|b| {
                            json!({
                                "blobId": b.blob_id,
                                "morseEntryId": b.morse_entry_id,
                                "sha256Hash": b.sha256_hash,
                                "sha256Verified": b.sha256_verified,
                                "arcAnchored": b.arc_anchored,
                                "used": b.used,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let proof_payload = json!({
                "schema": "puls.swarm-decision.v3",
                "agentKey": decision.agent_key,
                "slug": decision.slug,
                "question": decision.question,
                "marketAddress": contract_addr,
                "side": decision.side,
                "amountUsdc": decision.final_usdc,
                "txHash": tx_hash,
                "brier": decision.brier,
                "lmsrImpact": decision.lmsr_impact,
                "reasoning": decision.reasoning,
                "memoryEval": decision.memory_eval,
                "parentMemoryBlobs": parent_memory_blobs,
                "ts": chrono::Utc::now().to_rfc3339(),
            });
            let state_bg = Arc::clone(state);
            let slug_rec = format!("swarm-{}-{}", slug_clean, epoch_ms());
            let agent_key = decision.agent_key.clone();
            let side_rec = decision.side.clone();
            let amt_rec = format!("{:.2}", decision.final_usdc);
            let question_rec = decision.question.clone();
            let tx_hash_bg = tx_hash.clone();
            let mem_eval_bg = decision.memory_eval.clone();
            tokio::spawn(async move {
                if let Ok(res) = state_bg
                    .morse
                    .record_proof(RecordProofInput {
                        market_id: 1,
                        slug: slug_rec.clone(),
                        proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
                        payload: proof_payload,
                        anchor_onchain: std::env::var("PULS_WALRUS_REGISTRY_ADDRESS")
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false),
                    })
                    .await
                {
                    crate::routes_agent::record_recent_proof(
                        &state_bg,
                        &res,
                        Some(&agent_key),
                        Some(&side_rec),
                        Some(&amt_rec),
                        tx_hash_bg.as_deref(),
                        Some(&question_rec),
                    )
                    .await;
                    if let Some(me) = mem_eval_bg {
                        walrus_memory::record_memory_eval_run(
                            &state_bg,
                            json!({
                                "kind": "swarm_trade",
                                "agentKey": agent_key,
                                "slug": slug_rec,
                                "question": question_rec,
                                "side": side_rec,
                                "amountUsdc": amt_rec,
                                "walrusBlobId": res.walrus_blob_id,
                                "morseEntryId": res.entry_id,
                                "sha256Hash": res.sha256_hash,
                                "anchorTxHash": res.anchor.as_ref().map(|a| a.tx_hash.as_str()),
                                "memoryEval": me,
                                "timestamp": epoch_ms() / 1000,
                            }),
                        )
                        .await;
                    }
                }
            });
        }
    }

    info!(
        "[workers] {} executed on-chain {} ${:.2} on {} (txHash={:?})",
        spec.name, decision.side, decision.final_usdc, mkt.slug, tx_hash
    );
}

async fn run_agent_pipeline(
    state: &Arc<AppState>,
    spec: &SwarmAgentSpec,
    candidates: &[GammaCandidate],
) {
    let Some((owner_key, wid, addr)) = resolve_swarm_wallet(state, spec.key).await else {
        warn!("[workers] wallet not found for swarm agent {}", spec.key);
        return;
    };
    let bal = ensure_agent_wallet_balance(state, spec, &wid, &addr).await;

    maybe_exit_or_claim_agent_positions(state, spec, &wid, &addr).await;

    let creator_mkt = maybe_publish_fresh_signal(state, spec, candidates).await;
    maybe_buy_peer_signal(state, spec, &wid, bal).await;

    if bal < 0.25 {
        return;
    }

    let agent_uid = format!("agent_swarm_{}", spec.key);
    let skip_slugs = recent_agent_slugs(state, &agent_uid, &owner_key).await;
    let mut try_list = Vec::new();
    if let Some(cm) = creator_mkt
        && !skip_slugs.contains(&cm.slug)
    {
        try_list.push(cm);
    }
    for c in ranked_candidates_for_agent(spec.key, candidates, &skip_slugs)
        .into_iter()
        .take(3)
    {
        if !try_list.iter().any(|x| x.slug == c.slug) {
            try_list.push(c);
        }
    }

    for mkt in try_list.into_iter().take(2) {
        let mc = MarketCandidate {
            slug: &mkt.slug,
            question: &mkt.question,
            pm_yes: mkt.pm_yes,
            yes_shares: 0.0,
            no_shares: 0.0,
            liquidity_b: 25.0,
        };
        let Ok(mut decision) = evaluate_upgraded_trade_decision(state, spec, bal, &mc).await else {
            continue;
        };
        if decision.final_usdc < 0.05 && decision.calibrated_confidence >= 60 {
            decision.final_usdc = (bal * 0.02).clamp(0.10, 0.35);
        }
        if decision.final_usdc >= 0.05 && decision.final_usdc <= bal {
            execute_agent_contract_buy(state, spec, &wid, &addr, &mkt, &decision).await;
            break;
        }
    }
}

pub async fn run_one_swarm_cycle(state: &Arc<AppState>) {
    if !circle::is_configured() {
        return;
    }
    let Ok(_guard) = swarm_cycle_lock().try_lock() else {
        info!("[workers] previous swarm cycle still running; skipping overlap");
        return;
    };

    let candidates = Arc::new(fetch_live_gamma_candidates(state).await);
    if candidates.is_empty() {
        warn!("[workers] no open future Gamma markets available for swarm cycle");
        return;
    }

    // 1) Creators run first sequentially so each publishes & seals a distinct signal topic
    for spec in SWARM_AGENTS.iter().filter(|s| s.role == "creator") {
        run_agent_pipeline(state, spec, &candidates).await;
    }

    // 2) Traders run concurrently (each owns an isolated Circle SCA wallet)
    let mut set = tokio::task::JoinSet::new();
    for spec in SWARM_AGENTS.iter().filter(|s| s.role != "creator") {
        let st = Arc::clone(state);
        let cands = Arc::clone(&candidates);
        set.spawn(async move {
            run_agent_pipeline(&st, spec, &cands).await;
        });
    }
    while set.join_next().await.is_some() {}
}

/// Resolve past-deadline markets whose Polymarket outcome is already final so Claim/Sell UI stays accurate.
async fn resolve_expired_markets_batch(state: &AppState) {
    let Some(pool) = state.pg.as_ref() else {
        return;
    };
    let now_sec = (epoch_ms() / 1000).max(0);
    let Ok(rows) = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT slug, contract_address, COALESCE(deadline, 0)::bigint FROM deployed_markets \
         WHERE COALESCE(resolved, false) = false \
           AND COALESCE(archived, false) = false \
           AND deadline < $1 \
         ORDER BY deadline DESC LIMIT 50",
    )
    .bind(now_sec.saturating_sub(5))
    .fetch_all(pool)
    .await
    else {
        return;
    };
    if rows.is_empty() {
        return;
    }

    let contracts: Vec<String> = rows.iter().map(|(_, ca, _)| ca.clone()).collect();
    let chain_map = arc::batch_get_market_info(state, &contracts).await;
    let has_admin = arc::admin_signer().is_some();
    let mut changed = false;

    for (slug, contract, deadline) in rows {
        let low = contract.to_lowercase();
        let chain_info = chain_map.get(&low);
        if let Some(info) = chain_info
            && info.resolved
        {
            let _ = sqlx::query(
                "UPDATE deployed_markets SET resolved = true, outcome = $1 WHERE slug = $2",
            )
            .bind(info.outcome)
            .bind(&slug)
            .execute(pool)
            .await;
            state.emit_event(
                events::MARKET_RESOLVED,
                json!({ "slug": slug, "outcome": info.outcome }),
            );
            changed = true;
            continue;
        }
        let positions_micro = chain_info
            .map(|i| i.yes_outstanding.saturating_add(i.no_outstanding))
            .unwrap_or(0);
        if !has_admin {
            continue;
        }
        match arc::fetch_gamma_market_by_slug(state, &slug).await {
            Ok(Some(g)) => {
                if let GammaResolution::Resolvable(outcome) = ops::parse_gamma_resolution(&g)
                    && arc::resolve_market_onchain(&contract, outcome).await.is_ok()
                {
                    let _ = sqlx::query(
                        "UPDATE deployed_markets SET resolved = true, outcome = $1 WHERE slug = $2",
                    )
                    .bind(outcome)
                    .bind(&slug)
                    .execute(pool)
                    .await;
                    state.market_info_cache.invalidate(&low).await;
                    state.emit_event(
                        events::MARKET_RESOLVED,
                        json!({ "slug": slug, "outcome": outcome }),
                    );
                    changed = true;
                    info!(
                        "[workers] auto-resolved expired market {slug} -> {}",
                        if outcome { "YES" } else { "NO" }
                    );
                }
            }
            Ok(None) if now_sec - deadline > 3600 && positions_micro == 0 => {
                let _ =
                    sqlx::query("UPDATE deployed_markets SET archived = true WHERE slug = $1")
                        .bind(&slug)
                        .execute(pool)
                        .await;
                state.emit_event(events::MARKET_ARCHIVED, json!({ "slug": slug }));
                changed = true;
                info!("[workers] archived empty vanished expired market {slug}");
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    if changed {
        state.valkey.mark_stale_prefix("v1:markets:");
    }
}

async fn sweep_pending_limit_orders(state: &AppState) {
    let Some(pool) = state.pg.as_ref() else {
        return;
    };
    let pending = state.puls_cache.pending_limit_orders();
    if pending.is_empty() {
        return;
    }
    info!(
        "[workers] inspecting {} cached pending limit order(s)",
        pending.len()
    );
    for ord in pending.into_iter().take(25) {
        let Some(id) = ord.get("id").and_then(Value::as_str) else {
            continue;
        };
        let expires = ord
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp_millis() < epoch_ms())
            .unwrap_or(false);
        if expires {
            let _ = sqlx::query(
                "UPDATE limit_orders SET status = 'EXPIRED' WHERE id::text = $1 AND status = 'PENDING'",
            )
            .bind(id)
            .execute(pool)
            .await;
        }
    }
}

/// Spawn background workers gated strictly by `background_enabled()`.
pub fn spawn_background_workers(state: Arc<AppState>) {
    if !background_enabled() {
        info!("[workers] disabled on this dyno (WORKER_SPLIT=true, non-worker)");
        return;
    }

    // 1) Event-driven limit-order expiration / matching listener + boot sweep
    let st_orders = Arc::clone(&state);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(12)).await;
        sweep_pending_limit_orders(&st_orders).await;
        let mut rx = st_orders.event_tx.subscribe();
        while let Ok(evt) = rx.recv().await {
            if evt.event == events::TRADE_COMPLETE {
                sweep_pending_limit_orders(&st_orders).await;
            } else if evt.event == events::MARKET_RESOLVED
                && let Some(outcome_yes) = evt.payload.get("outcome").and_then(Value::as_bool)
                && let Some(slug) = evt.payload.get("slug").and_then(Value::as_str)
            {
                let pred = evt
                    .payload
                    .get("predictedProb")
                    .and_then(Value::as_f64)
                    .unwrap_or(if outcome_yes { 0.6 } else { 0.4 });
                let agent_key = evt
                    .payload
                    .get("agentKey")
                    .and_then(Value::as_str)
                    .unwrap_or("vega");
                st_orders.record_brier_sample(agent_key, pred, outcome_yes);
                info!("[workers] recorded Brier outcome for {agent_key} on {slug}");
            }
        }
    });

    // 1b) Background Walrus signal vault sealer (commits published signals onto Walrus + Arc)
    crate::signal_vault::spawn_background_signal_sealer(Arc::clone(&state));

    // 1b-2) Background Sui PoW auto-faucet + SUI->WAL auto-swap keeper
    crate::sui_faucet::spawn_background_faucet_keeper(state.http.clone());

    // 1b-3) Retry Walrus anchors that were deferred during an epoch change
    crate::walrus_memory::spawn_anchor_keeper(Arc::clone(&state));

    // 1c) Background settlement reconciler for past-deadline Arc markets
    let st_resolve = Arc::clone(&state);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(25)).await;
        let mut tick = tokio::time::interval(Duration::from_secs(30 * 60));
        loop {
            tick.tick().await;
            resolve_expired_markets_batch(&st_resolve).await;
        }
    });

    // 1d) Periodic staggered cache pre-warmer for hot read endpoints so users get ~1ms L1 hits
    // without saturating PostgreSQL with concurrent full-table scans.
    let st_warm = Arc::clone(&state);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        let mut cycle: u64 = 0;
        loop {
            tick.tick().await;
            let _ = crate::routes_trade::get_market_activity_agg(&st_warm).await;

            // Phase 1 (every 60s): fast/hot user-facing feeds (markets, stats, live, signals, feed, proofs)
            let (stats, live, master_mkts) = tokio::join!(
                crate::routes_trade::compute_stats(&st_warm),
                crate::routes_trade::compute_live(&st_warm),
                crate::routes_trade::compute_markets_list(&st_warm, 150, 0),
            );
            st_warm.valkey.set_json("v1:/api/stats", &stats, 180).await;
            st_warm.valkey.set_json("v1:/api/live", &live, 90).await;

            if let Value::Array(ref all_mkts) = master_mkts
                && !all_mkts.is_empty()
            {
                st_warm
                    .valkey
                    .set_json("v1:markets:master:150", &master_mkts, 180)
                    .await;
                for (lim, off) in [(100usize, 0usize), (50, 0), (50, 50), (15, 0), (10, 0)] {
                    let slice = Value::Array(all_mkts.iter().skip(off).take(lim).cloned().collect());
                    st_warm
                        .valkey
                        .set_json(&format!("v1:markets:slice:{lim}:{off}"), &slice, 180)
                        .await;
                }
            }

            let (sigs, feed, proofs, econ) = tokio::join!(
                crate::signal_vault::compute_public_signals(&st_warm),
                crate::routes_social::compute_agents_feed(&st_warm, 40),
                crate::routes_agent::compute_recent_proofs(&st_warm),
                crate::routes_trade::compute_economy_feed(&st_warm, 100),
            );
            if sigs
                .get("signals")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                st_warm.valkey.set_json("v1:signals:public", &sigs, 180).await;
            }
            st_warm.valkey.set_json("v1:agents:feed:40", &feed, 150).await;
            if proofs
                .get("proofs")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                st_warm
                    .valkey
                    .set_json("v1:proofs:recent:response", &proofs, 180)
                    .await;
            }
            st_warm.valkey.set_json("v1:economy:feed:100", &econ, 180).await;

            // Phase 2 (boot + every 3m): heavier aggregations (leaderboard, roster, pnl, blog, memory-eval)
            if cycle % 3 == 0 {
                let (lb_master, roster, pnl, blog, mem_stats) = tokio::join!(
                    crate::routes_trade::compute_leaderboard_master(&st_warm),
                    crate::routes_core::compute_agents_roster(&st_warm),
                    crate::routes_social::compute_agents_pnl(&st_warm, "all"),
                    crate::routes_social::compute_blog_list(&st_warm, 30, None, None),
                    crate::walrus_memory::compute_memory_eval_stats(&st_warm),
                );
                if lb_master.as_array().is_some_and(|a| !a.is_empty()) {
                    st_warm.valkey.mark_stale_prefix("lb:v3:");
                    st_warm.valkey.set_json("lb:v3:master_all", &lb_master, 300).await;
                }
                st_warm.valkey.set_json("v1:agents:roster", &roster, 300).await;
                st_warm.valkey.set_json("v1:agents:pnl:all", &pnl, 300).await;
                st_warm.valkey.set_json("v1:blog:list:30::", &blog, 300).await;
                st_warm
                    .valkey
                    .set_json("v1:walrus:memory-eval:stats", &mem_stats, 300)
                    .await;
            }
            cycle = cycle.wrapping_add(1);
        }
    });

    // 2) Autonomous upgraded AI Swarm loop (runs immediately 10s after boot, then periodic)
    let swarm_on = std::env::var("AGENT_SWARM")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("true");
    if swarm_on {
        let interval_min: u64 = std::env::var("AGENT_SWARM_INTERVAL_MIN")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(10);
        let st_swarm = Arc::clone(&state);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_min * 60));
            loop {
                ticker.tick().await;
                run_one_swarm_cycle(&st_swarm).await;
            }
        });
        info!("[workers] upgraded AI Swarm scheduler armed (initial 10s, then every {interval_min}m)");
    } else {
        warn!("[workers] AGENT_SWARM not 'true'; autonomous trading cadence standing by");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_swarm_agent_handles_all_wallet_prefixes() {
        assert_eq!(find_swarm_agent("vega").map(|a| a.key), Some("vega"));
        assert_eq!(find_swarm_agent("agent_striker").map(|a| a.key), Some("striker"));
        assert_eq!(
            find_swarm_agent("agent_swarm_atlas").map(|a| a.key),
            Some("atlas")
        );
        assert_eq!(
            find_swarm_agent("agent_agent_swarm_nova").map(|a| a.key),
            Some("nova")
        );
        assert!(find_swarm_agent("unknown").is_none());
    }

    #[test]
    fn parse_gamma_pm_yes_accepts_array_and_stringified_json() {
        let m_arr = json!({ "outcomePrices": ["0.64", "0.36"] });
        let m_str = json!({ "outcomePrices": "[0.42, 0.58]" });
        assert!((parse_gamma_pm_yes(&m_arr).unwrap() - 0.64).abs() < 1e-6);
        assert!((parse_gamma_pm_yes(&m_str).unwrap() - 0.42).abs() < 1e-6);
    }

    #[test]
    fn domain_scoring_prefers_matching_vertical_and_filters_recent() {
        let cands = vec![
            GammaCandidate {
                slug: "champions-league-final".into(),
                question: "Will Real Madrid win the Champions League?".into(),
                pm_yes: 0.45,
                deadline: 2_000_000_000,
            },
            GammaCandidate {
                slug: "btc-150k".into(),
                question: "Will Bitcoin reach $150k?".into(),
                pm_yes: 0.35,
                deadline: 2_000_000_000,
            },
        ];
        let mut skip = HashSet::new();
        let striker_ranked = ranked_candidates_for_agent("striker", &cands, &skip);
        assert_eq!(striker_ranked[0].slug, "champions-league-final");

        let atlas_ranked = ranked_candidates_for_agent("atlas", &cands, &skip);
        assert_eq!(atlas_ranked[0].slug, "btc-150k");

        skip.insert("btc-150k".into());
        let atlas_filtered = ranked_candidates_for_agent("atlas", &cands, &skip);
        assert_eq!(atlas_filtered.len(), 1);
        assert_eq!(atlas_filtered[0].slug, "champions-league-final");
    }
}
