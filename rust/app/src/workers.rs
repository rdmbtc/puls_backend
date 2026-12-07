use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::arc;
use crate::circle;
use crate::morse::{PROOF_TYPE_AI_TRADE_RECEIPT, RecordProofInput};
use crate::research;
use crate::state::{AppState, background_enabled, epoch_ms, events};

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
        persona: "Macro strategist publishing structured probabilistic signals backed by real sources.",
        brain: "fast",
    },
    SwarmAgentSpec {
        key: "nova",
        name: "Nova 🌐",
        role: "creator",
        strategy: "geopolitical + policy signal curator",
        persona: "Policy and geopolitical specialist synthesizing primary news flows into crisp forecasts.",
        brain: "fast",
    },
    SwarmAgentSpec {
        key: "striker",
        name: "Striker ⚽",
        role: "creator",
        strategy: "sports + live event alpha",
        persona: "Sports & live tournaments quant pricing injury, form, and venue catalysts.",
        brain: "fast",
    },
];

pub fn find_swarm_agent(key: &str) -> Option<&'static SwarmAgentSpec> {
    let clean = key
        .trim()
        .strip_prefix("agent_swarm_")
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
}

pub struct MarketCandidate<'a> {
    pub slug: &'a str,
    pub question: &'a str,
    pub pm_yes: f64,
    pub yes_shares: f64,
    pub no_shares: f64,
    pub liquidity_b: f64,
}

/// Evaluate one market candidate for a swarm agent using:
/// 1) Live web research + CoinMarketCap crypto oracle
/// 2) Multi-provider LLM reasoning
/// 3) Historical Brier-score log-odds shrinkage toward market consensus
/// 4) Fractional Kelly position sizing (`kelly-wasm-rs`)
/// 5) LMSR pre-trade marginal price-impact & slippage guard
pub async fn evaluate_upgraded_trade_decision(
    state: &AppState,
    spec: &SwarmAgentSpec,
    bankroll_usdc: f64,
    mkt: &MarketCandidate<'_>,
) -> Result<UpgradedDecisionOutput, String> {
    let slug = mkt.slug;
    let question = mkt.question;
    let pm_yes = mkt.pm_yes;
    let yes_shares = mkt.yes_shares;
    let no_shares = mkt.no_shares;
    let liquidity_b = mkt.liquidity_b;
    let mut research = research::research_question(state, question, 4).await;
    let symbols = research::extract_crypto_symbols(question);
    let crypto_str = if !symbols.is_empty() {
        research::fetch_crypto_prices(state, &symbols)
            .await
            .map(|p| format!("\nLive Crypto Oracle:\n{p}\n"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let sys = format!(
        "You are {}, a quantitative prediction forecaster ({}). Strategy: {}. \
         Return ONE strict JSON object only: \
         {{\"side\":\"YES\"|\"NO\",\"confidence\":<integer 0-100>,\"reasoning\":\"<2-3 concrete sentences citing web evidence>\",\"counterargument\":\"<strongest falsifying scenario>\",\"riskNote\":\"<downside risk summary>\"}}",
        spec.name, spec.persona, spec.strategy
    );
    let user_msg = format!(
        "Market: \"{question}\" (slug: {slug})\nMarket YES consensus: {:.1}%\n{}\nWeb research:\n{}",
        pm_yes * 100.0,
        crypto_str,
        if research.brief.is_empty() {
            "(no live search results)"
        } else {
            &research.brief
        }
    );

    let prefer_heavy = spec.brain == "heavy";
    let (side, raw_conf, reasoning, counterargument, risk_note) = match state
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
            (s, conf, rsn, ca, rn)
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
            )
        }
    };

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

    // Fractional Kelly sizing via Wave 1 gated crate `kelly-wasm-rs`
    let kelly_res = kelly_wasm_rs::port::compute_kelly_size(json!({
        "confidence": brier.calibrated_probability,
        "marketPrice": prior.clamp(0.05, 0.95),
        "side": side,
        "bankrollUsdc": bankroll_usdc,
        "maxFraction": 0.08,
        "minBet": 0.05,
        "maxBet": 5.0
    }))
    .unwrap_or_else(|_| json!({ "shouldTrade": true, "amountUsdc": 0.1 }));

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

    // Pre-trade LMSR marginal price impact & slippage cap (<= 8% shift per trade)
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
    })
}

pub async fn run_one_swarm_cycle(state: &Arc<AppState>) {
    if !circle::is_configured() {
        return;
    }
    let Ok(gamma_val) = arc::fetch_gamma(
        state,
        "/markets?limit=12&active=true&closed=false&order=volume&ascending=false",
    )
    .await
    else {
        return;
    };
    let Some(first) = gamma_val.as_array().and_then(|a| a.first()) else {
        return;
    };
    let Some(slug) = first.get("slug").and_then(Value::as_str) else {
        return;
    };
    let question = first
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or(slug);
    let pm_yes = first
        .get("outcomePrices")
        .and_then(|p| p.get(0))
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .unwrap_or(0.5)
        .clamp(0.05, 0.95);

    let spec = &SWARM_AGENTS[0];
    let agent_uid = format!("agent_swarm_{}", spec.key);
    let Some(wallet_id) = circle::get_wallet_id(state, &agent_uid).await else {
        return;
    };
    let info = circle::get_wallet_info(state, &wallet_id).await;
    let balance = info.usdc_balance.parse::<f64>().unwrap_or(0.0);
    if balance < 0.25 {
        return;
    }

    let mkt = MarketCandidate {
        slug,
        question,
        pm_yes,
        yes_shares: 0.0,
        no_shares: 0.0,
        liquidity_b: 25.0,
    };
    let Ok(decision) = evaluate_upgraded_trade_decision(state, spec, balance, &mkt).await else {
        return;
    };

    if decision.final_usdc < 0.05 {
        return;
    }

    // Record qualitative decision receipt to Walrus via Morse FIFO queue (non-fatal)
    let morse_enabled = std::env::var("MORSE_AUTO_PROOFS")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("true");
    if morse_enabled {
        let proof_payload = json!({
            "schema": "puls.swarm-decision.v2",
            "agentKey": decision.agent_key,
            "slug": decision.slug,
            "side": decision.side,
            "amountUsdc": decision.final_usdc,
            "brier": decision.brier,
            "lmsrImpact": decision.lmsr_impact,
            "reasoning": decision.reasoning,
            "ts": chrono::Utc::now().to_rfc3339(),
        });
        let slug_clean: String = slug
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
            .take(64)
            .collect();
        if !slug_clean.is_empty() {
            let state_bg = Arc::clone(state);
            let slug_rec = format!("swarm-{}-{}", slug_clean, epoch_ms());
            let agent_key = decision.agent_key;
            let side_rec = decision.side.clone();
            let amt_rec = format!("{:.2}", decision.final_usdc);
            let question_rec = decision.question.clone();
            tokio::spawn(async move {
                if let Ok(res) = state_bg
                    .morse
                    .record_proof(RecordProofInput {
                        market_id: 1,
                        slug: slug_rec,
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
                        None,
                        Some(&question_rec),
                    )
                    .await;
                }
            });
        }
    }

    if let Some(pool) = state.pg.as_ref() {
        let msg = json!({
            "action": "go",
            "agentName": spec.name,
            "role": spec.role,
            "brain": "AI",
            "question": decision.question,
            "slug": decision.slug,
            "side": decision.side,
            "amount": decision.final_usdc,
            "confidence": decision.calibrated_confidence,
            "rawConfidence": decision.raw_confidence,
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
    }
    state.emit_event(
        events::NOTIFICATION_CREATED,
        json!({
            "user_id": agent_uid,
            "type": "agent_decision",
            "slug": decision.slug,
            "side": decision.side,
            "amount": decision.final_usdc,
        }),
    );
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
            let _ = sqlx::query("UPDATE limit_orders SET status = 'EXPIRED' WHERE id::text = $1 AND status = 'PENDING'")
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

    // 2) Autonomous upgraded AI Swarm loop (off unless AGENT_SWARM=true & Circle credentials set)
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
            tokio::time::sleep(Duration::from_secs(60)).await;
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_min * 60));
            loop {
                ticker.tick().await;
                run_one_swarm_cycle(&st_swarm).await;
            }
        });
        info!("[workers] upgraded AI Swarm scheduler armed (every {interval_min}m)");
    } else {
        warn!("[workers] AGENT_SWARM not 'true'; autonomous trading cadence standing by");
    }
}
