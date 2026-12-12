use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use crate::arc;
use crate::circle;
use crate::state::AppState;
use crate::workers;

const CIRCLE_FAUCET_URL: &str = "https://api.circle.com/v1/faucet/drips";
const ARC_FAUCET_BLOCKCHAIN: &str = "ARC-TESTNET";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GammaResolution {
    Resolvable(bool),
    Open,
    Gone,
    Indeterminate,
    FetchError,
}

impl GammaResolution {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Resolvable(true) => "resolvable:YES",
            Self::Resolvable(false) => "resolvable:NO",
            Self::Open => "open",
            Self::Gone => "gone",
            Self::Indeterminate => "indeterminate",
            Self::FetchError => "pm_error",
        }
    }
}

/// Entrypoint for `server ops <subcommand> [flags]`. Returns process exit code.
pub async fn run_cli(args: &[String]) -> i32 {
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" || args[0] == "help" {
        print_help();
        return 0;
    }

    let sub = args[0].as_str();
    let flags = &args[1..];
    let state = AppState::from_env().await;

    match sub {
        "cleanup-markets" => {
            let execute = flags.iter().any(|f| f == "--execute");
            cmd_cleanup_markets(&state, execute).await
        }
        "topup-agents" => {
            let once = flags.iter().any(|f| f == "--once");
            let dry_run = flags.iter().any(|f| f == "--dry-run");
            cmd_topup_agents(&state, once, dry_run).await
        }
        "sync-claims" => cmd_sync_claims(&state).await,
        "swarm-tick" => {
            info!("[ops] running single upgraded AI swarm cycle");
            workers::run_one_swarm_cycle(&state).await;
            info!("[ops] swarm-tick finished");
            0
        }
        other => {
            eprintln!("Unknown ops subcommand: {other}");
            print_help();
            1
        }
    }
}

pub fn print_help() {
    println!(
        "\
Puls Rust Backend (Pure Binary)

Usage:
  server                          Start HTTP + WebSocket server (plus background workers per WORKER_SPLIT)
  server ops <command> [options]  Run native Rust maintenance CLI tasks

Ops Commands:
  cleanup-markets [--execute]     Resolve past-deadline markets settled on Polymarket or archive dead ones
  topup-agents [--once] [--dry-run] Top up AI swarm & house wallets via Circle faucet (or treasury memo fallback)
  sync-claims                     Backfill missing CLAIM settlement rows into trades table (idempotent)
  swarm-tick                      Execute a single upgraded AI swarm research + Brier + LMSR + Walrus proof cycle"
    );
}

pub(crate) fn parse_gamma_resolution(list_or_obj: &Value) -> GammaResolution {
    let m = match list_or_obj {
        Value::Array(arr) => match arr.first() {
            Some(first) => first,
            None => return GammaResolution::Gone,
        },
        Value::Object(obj) if !obj.is_empty() => list_or_obj,
        _ => return GammaResolution::Gone,
    };
    let uma_resolved = m
        .get("umaResolutionStatus")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("resolved"));
    let closed = m.get("closed").and_then(Value::as_bool) == Some(true)
        || m.get("resolved").and_then(Value::as_bool) == Some(true)
        || uma_resolved;
    if !closed {
        return GammaResolution::Open;
    }
    if let Some(cons) = m.get("consensusOutcome").and_then(Value::as_str) {
        if cons.eq_ignore_ascii_case("YES") {
            return GammaResolution::Resolvable(true);
        }
        if cons.eq_ignore_ascii_case("NO") {
            return GammaResolution::Resolvable(false);
        }
    }
    let prices_opt: Option<Vec<Value>> = m.get("outcomePrices").and_then(|v| match v {
        Value::Array(a) => Some(a.clone()),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s).ok(),
        _ => None,
    });
    if let Some(prices) = prices_opt {
        let p0 = prices
            .first()
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0.5);
        let p1 = prices
            .get(1)
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(0.5);
        if p0 > 0.9 {
            return GammaResolution::Resolvable(true);
        }
        if p1 > 0.9 {
            return GammaResolution::Resolvable(false);
        }
    }
    GammaResolution::Indeterminate
}

async fn cmd_cleanup_markets(state: &Arc<AppState>, execute: bool) -> i32 {
    let Some(pool) = state.pg.as_ref() else {
        eprintln!("[cleanup-markets] DATABASE_URL / NEON_DATABASE_URL is not connected");
        return 1;
    };
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let rows = match sqlx::query_as::<_, (String, String, i64, bool, bool)>(
        "SELECT slug, contract_address, COALESCE(deadline, 0)::bigint, \
                COALESCE(is_user_created, false), COALESCE(created_by_agent, false) \
         FROM deployed_markets \
         WHERE COALESCE(resolved, false) = false \
           AND COALESCE(archived, false) = false \
         ORDER BY deadline ASC LIMIT 1000",
    )
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[cleanup-markets] Postgres query failed: {e}");
            return 1;
        }
    };

    println!(
        "{} unresolved market(s) inspected. Mode: {}",
        rows.len(),
        if execute { "EXECUTE" } else { "DRY RUN" }
    );

    let mut resolved = Vec::new();
    let mut archived = Vec::new();
    let mut active_kept = Vec::new();
    let mut failed = Vec::new();

    for (slug, contract, db_deadline, is_user_created, created_by_agent) in rows {
        let chain_info = arc::get_market_info_cached(state, &contract).await.ok();
        let mut positions_micro: u128 = 0;
        let effective_deadline = chain_info
            .as_ref()
            .and_then(|i| i64::try_from(i.deadline).ok())
            .filter(|&d| d > 0)
            .unwrap_or(db_deadline);

        if let Some(ref info) = chain_info {
            if info.resolved {
                if execute
                    && let Err(e) = sqlx::query(
                        "UPDATE deployed_markets SET resolved = true, outcome = $1 WHERE slug = $2",
                    )
                    .bind(info.outcome)
                    .bind(&slug)
                    .execute(pool)
                    .await
                {
                    failed.push(format!("{slug}: DB sync failed: {e}"));
                    continue;
                }
                resolved.push(format!("{slug} (on-chain already, DB synced)"));
                continue;
            }
            positions_micro = info.yes_outstanding.saturating_add(info.no_outstanding);
        }

        let (gamma_res, stale_meta) = match arc::fetch_gamma_market_by_slug(state, &slug).await {
            Ok(Some(m)) => (
                parse_gamma_resolution(&m),
                arc::is_stale_gamma_market(&m, &slug, now_sec),
            ),
            Ok(None) => (
                GammaResolution::Gone,
                arc::slug_event_date_passed(&slug, now_sec),
            ),
            Err(_) => (GammaResolution::FetchError, false),
        };
        tokio::time::sleep(Duration::from_millis(80)).await;

        let past_deadline = effective_deadline <= now_sec.saturating_sub(5);
        if past_deadline {
            if let GammaResolution::Resolvable(outcome) = gamma_res {
                if execute {
                    match arc::resolve_market_onchain(&contract, outcome).await {
                        Ok(tx_hash) => {
                            if let Err(e) = sqlx::query(
                                "UPDATE deployed_markets SET resolved = true, outcome = $1 WHERE slug = $2",
                            )
                            .bind(outcome)
                            .bind(&slug)
                            .execute(pool)
                            .await
                            {
                                failed.push(format!("{slug}: DB update failed after {tx_hash}: {e}"));
                                continue;
                            }
                            resolved.push(format!(
                                "{slug} -> {} ({tx_hash})",
                                if outcome { "YES" } else { "NO" }
                            ));
                            tokio::time::sleep(Duration::from_millis(450)).await;
                        }
                        Err(e) => failed.push(format!("{slug}: {e}")),
                    }
                } else {
                    resolved.push(format!("{slug} -> {}", if outcome { "YES" } else { "NO" }));
                }
            } else {
                if execute
                    && let Err(e) =
                        sqlx::query("UPDATE deployed_markets SET archived = true WHERE slug = $1")
                            .bind(&slug)
                            .execute(pool)
                            .await
                {
                    failed.push(format!("{slug}: archive failed: {e}"));
                    continue;
                }
                let pos_note = if positions_micro > 0 {
                    format!(", {:.2} shares outstanding", (positions_micro as f64) / 1e6)
                } else {
                    String::new()
                };
                archived.push(format!(
                    "{slug} (expired, {}{pos_note})",
                    gamma_res.label()
                ));
            }
            continue;
        }

        // Future contract deadline: only archive mirrored Polymarket entries that already
        // closed/vanished on Gamma or embed an elapsed fixture date; keep live native & future PM markets.
        let is_native = is_user_created || created_by_agent;
        let should_archive_future = (!is_native
            && (matches!(
                gamma_res,
                GammaResolution::Resolvable(_) | GammaResolution::Gone
            ) || stale_meta))
            || (is_native && arc::slug_event_date_passed(&slug, now_sec));

        if should_archive_future {
            if execute
                && let Err(e) =
                    sqlx::query("UPDATE deployed_markets SET archived = true WHERE slug = $1")
                        .bind(&slug)
                        .execute(pool)
                        .await
            {
                failed.push(format!("{slug}: archive failed: {e}"));
                continue;
            }
            let pos_note = if positions_micro > 0 {
                format!(", {:.2} shares outstanding", (positions_micro as f64) / 1e6)
            } else {
                String::new()
            };
            archived.push(format!(
                "{slug} (future dl={effective_deadline}, stale/settled: {}{pos_note})",
                gamma_res.label()
            ));
        } else {
            active_kept.push(format!("{slug} (dl={effective_deadline})"));
        }
    }

    if execute {
        state.valkey.mark_stale_prefix("v1:markets:");
    }

    println!(
        "\n=== SUMMARY ({}) ===",
        if execute {
            "applied"
        } else {
            "dry run - rerun with --execute"
        }
    );
    println!("Resolved on-chain: {}", resolved.len());
    for s in &resolved {
        println!("  [ok] {s}");
    }
    println!("Archived: {}", archived.len());
    for s in &archived {
        println!("  [--] {s}");
    }
    println!("Kept active: {}", active_kept.len());
    println!("Failed: {}", failed.len());
    for s in &failed {
        println!("  [!!] {s}");
    }
    if failed.is_empty() { 0 } else { 1 }
}

fn build_wallet_patterns(extra_env: &str) -> Vec<String> {
    let mut patterns = vec![
        "agent_agent_swarm_%".to_string(),
        "agent_house_pulse".to_string(),
    ];
    for item in extra_env
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if item.contains('%') {
            patterns.push(item.to_string());
        } else {
            patterns.push(format!("{item}%"));
        }
    }
    patterns
}

async fn request_circle_faucet(state: &AppState, address: &str) -> Result<(), (u16, String)> {
    let api_key = circle::api_key().ok_or((401, "CIRCLE_API_KEY not set".to_string()))?;
    let resp = state
        .http
        .post(CIRCLE_FAUCET_URL)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&json!({
            "address": address,
            "blockchain": ARC_FAUCET_BLOCKCHAIN,
            "usdc": true,
            "native": false,
        }))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| (502, e.to_string()))?;

    let status = resp.status().as_u16();
    if status == 204 || resp.status().is_success() {
        return Ok(());
    }
    let body = resp.text().await.unwrap_or_default();
    Err((status, body.chars().take(300).collect()))
}

async fn topup_once(
    state: &AppState,
    pool: &PgPool,
    dry_run: bool,
    min_usdc: f64,
    fallback_usdc: f64,
) {
    let extra = std::env::var("TOPUP_INCLUDE").unwrap_or_default();
    let patterns = build_wallet_patterns(&extra);
    let rows = match sqlx::query_as::<_, (String, String)>(
        "SELECT user_id, wallet_id FROM wallets WHERE user_id LIKE ANY($1) ORDER BY user_id",
    )
    .bind(&patterns)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("[topup] DB wallet lookup failed: {e}");
            return;
        }
    };

    if rows.is_empty() {
        println!("[topup] no agent wallets found in DB");
        return;
    }

    for (uid, wid) in rows {
        let addr = circle::get_wallet_info(state, &wid).await.address;
        if addr.is_empty() {
            println!("[topup] {uid} -> no-address");
            continue;
        }
        let Ok(micro) = arc::get_usdc_balance_micro(state, &addr).await else {
            println!("[topup] {uid} {addr} -> balance-read-failed");
            continue;
        };
        let bal = (micro as f64) / 1_000_000.0;
        if bal >= min_usdc {
            println!("[topup] {uid} {addr} bal={bal:.2} OK");
            continue;
        }
        if dry_run {
            println!("[topup] {uid} {addr} bal={bal:.2} < {min_usdc:.2} -> dry-run");
            continue;
        }
        match request_circle_faucet(state, &addr).await {
            Ok(()) => println!("[topup] {uid} {addr} bal={bal:.2} < {min_usdc:.2} -> dripped"),
            Err((code, msg)) => {
                let agent_key = uid.strip_prefix("agent_").unwrap_or(&uid);
                match arc::send_treasury_memo_transfer(&addr, agent_key, fallback_usdc).await {
                    Ok(tx) => println!(
                        "[topup] {uid} {addr} bal={bal:.2} -> faucet({code})+treasury {fallback_usdc:.2} USDC ({tx})"
                    ),
                    Err(fb_err) => println!(
                        "[topup] {uid} {addr} bal={bal:.2} -> faucet({code}: {msg})+treasury-failed ({fb_err})"
                    ),
                }
            }
        }
    }
}

async fn cmd_topup_agents(state: &AppState, once: bool, dry_run: bool) -> i32 {
    let Some(pool) = state.pg.as_ref() else {
        eprintln!("[topup] DATABASE_URL / NEON_DATABASE_URL is not connected");
        return 1;
    };
    let min_usdc = std::env::var("TOPUP_MIN_USDC")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(2.0)
        .max(0.5);
    let fallback_usdc = std::env::var("TOPUP_FALLBACK_USDC")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(20.0)
        .max(1.0);
    let interval_min = std::env::var("TOPUP_INTERVAL_MIN")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(30)
        .max(5);

    println!(
        "[topup] start (min={min_usdc:.2} USDC{}) faucet={CIRCLE_FAUCET_URL}",
        if dry_run { ", DRY RUN" } else { "" }
    );
    topup_once(state, pool, dry_run, min_usdc, fallback_usdc).await;
    if once {
        return 0;
    }

    println!("[topup] loop every {interval_min} min (Ctrl-C to exit)");
    let mut tick = tokio::time::interval(Duration::from_secs(interval_min * 60));
    tick.tick().await;
    loop {
        tokio::select! {
            _ = tick.tick() => topup_once(state, pool, dry_run, min_usdc, fallback_usdc).await,
            _ = tokio::signal::ctrl_c() => {
                println!("[topup] shutting down");
                return 0;
            }
        }
    }
}

#[derive(Default)]
struct AgentMarketPos {
    shares_yes: f64,
    shares_no: f64,
    claimed: f64,
}

fn format_deadline_iso(raw: Option<i64>) -> String {
    match raw {
        Some(ts) if ts > 1_000_000_000_000 => chrono::DateTime::from_timestamp_millis(ts)
            .unwrap_or_default()
            .to_rfc3339(),
        Some(ts) if ts > 0 => chrono::DateTime::from_timestamp(ts, 0)
            .unwrap_or_default()
            .to_rfc3339(),
        _ => chrono::Utc::now().to_rfc3339(),
    }
}

async fn cmd_sync_claims(state: &AppState) -> i32 {
    let Some(pool) = state.pg.as_ref() else {
        eprintln!("[sync-claims] DATABASE_URL / NEON_DATABASE_URL is not connected");
        return 1;
    };

    let markets = match sqlx::query_as::<_, (String, bool, Option<i64>)>(
        "SELECT contract_address, outcome, deadline::bigint FROM deployed_markets \
         WHERE resolved = true AND outcome IS NOT NULL AND contract_address IS NOT NULL LIMIT 5000",
    )
    .fetch_all(pool)
    .await
    {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[sync-claims] deployed_markets query failed: {e}");
            return 1;
        }
    };

    let mut outcome_by_market: HashMap<String, (bool, String)> = HashMap::new();
    for (ca, outcome, deadline) in markets {
        outcome_by_market.insert(ca.to_lowercase(), (outcome, format_deadline_iso(deadline)));
    }
    if outcome_by_market.is_empty() {
        println!("[sync-claims] done - 0 CLAIM rows inserted");
        return 0;
    }

    let trades = match sqlx::query_as::<_, (String, f64, Option<String>, Option<String>, String, Option<f64>)>(
        "SELECT user_id, COALESCE(usdc_amount, 0)::float8, tx_hash, side, market_id, COALESCE(entry_price, 0.5)::float8 \
         FROM trades WHERE state = 'COMPLETE' AND user_id LIKE 'agent_%' LIMIT 300000",
    )
    .fetch_all(pool)
    .await
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[sync-claims] trades query failed: {e}");
            return 1;
        }
    };

    let existing: Vec<String> = sqlx::query_scalar(
        "SELECT tx_hash FROM trades WHERE tx_hash LIKE 'claim_sync:%' AND tx_hash IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let existing_hashes: HashSet<String> = existing.into_iter().map(|s| s.to_lowercase()).collect();

    let mut seen_tx: HashSet<String> = HashSet::new();
    let mut per_market: HashMap<(String, String), AgentMarketPos> = HashMap::new();
    for (uid, amt, tx_hash, side_opt, market_id, entry_price) in trades {
        if amt == 0.0 {
            continue;
        }
        if let Some(ref th) = tx_hash
            && !th.is_empty()
            && !seen_tx.insert(th.to_lowercase())
        {
            continue;
        }
        let mlow = market_id.to_lowercase();
        if !outcome_by_market.contains_key(&mlow) {
            continue;
        }
        let side = side_opt.unwrap_or_else(|| "YES".to_string());
        let price = if entry_price.unwrap_or(0.5) > 0.0 {
            entry_price.unwrap_or(0.5)
        } else {
            0.5
        };
        let pos = per_market.entry((uid, mlow)).or_default();
        if amt < 0.0 {
            let sh = amt.abs() / price;
            if side == "YES" {
                pos.shares_yes = (pos.shares_yes - sh).max(0.0);
            } else if side == "NO" {
                pos.shares_no = (pos.shares_no - sh).max(0.0);
            }
        } else if side == "CLAIM" {
            pos.claimed += amt;
        } else if side == "YES" {
            pos.shares_yes += amt / price;
        } else {
            pos.shares_no += amt / price;
        }
    }

    let mut inserted = 0usize;
    for ((uid, market), pos) in per_market {
        if pos.claimed > 1e-6 {
            continue;
        }
        let Some((outcome, created_iso)) = outcome_by_market.get(&market) else {
            continue;
        };
        let payout = if *outcome {
            pos.shares_yes
        } else {
            pos.shares_no
        };
        if payout <= 1e-6 {
            continue;
        }
        let prefix: String = market.chars().take(24).collect();
        let tx_hash = format!("claim_sync:{prefix}:{uid}");
        if existing_hashes.contains(&tx_hash.to_lowercase()) {
            continue;
        }
        let rounded = (payout * 1e6).round() / 1e6;
        let res = sqlx::query(
            "INSERT INTO trades (tx_id, user_id, market_id, side, usdc_amount, entry_price, question, state, tx_hash, created_at) \
             VALUES ($1, $2, $3, 'CLAIM', $4, 0, 'Settlement payout (synced)', 'COMPLETE', $5, $6::timestamptz) \
             ON CONFLICT DO NOTHING",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&uid)
        .bind(&market)
        .bind(rounded)
        .bind(&tx_hash)
        .bind(created_iso)
        .execute(pool)
        .await;
        match res {
            Ok(done) => inserted += done.rows_affected() as usize,
            Err(e) => warn!("[sync-claims] insert failed for {uid} {market}: {e}"),
        }
    }

    println!("[sync-claims] done - {inserted} CLAIM rows inserted");
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pm_resolution_handles_consensus_and_outcome_prices() {
        let yes_cons = json!([{ "closed": true, "consensusOutcome": "YES" }]);
        assert_eq!(
            parse_gamma_resolution(&yes_cons),
            GammaResolution::Resolvable(true)
        );

        let no_prices = json!([{ "closed": true, "outcomePrices": "[\"0.02\",\"0.98\"]" }]);
        assert_eq!(
            parse_gamma_resolution(&no_prices),
            GammaResolution::Resolvable(false)
        );

        let open = json!([{ "closed": false, "outcomePrices": "[\"0.99\",\"0.01\"]" }]);
        assert_eq!(parse_gamma_resolution(&open), GammaResolution::Open);
        assert_eq!(parse_gamma_resolution(&json!([])), GammaResolution::Gone);

        let single_obj = json!({
            "closed": true,
            "umaResolutionStatus": "resolved",
            "outcomePrices": ["0", "1"]
        });
        assert_eq!(
            parse_gamma_resolution(&single_obj),
            GammaResolution::Resolvable(false)
        );
    }

    #[test]
    fn wallet_patterns_merge_defaults_and_extras() {
        let pats = build_wallet_patterns("agent_custom_1,agent_exact_%");
        assert_eq!(
            pats,
            vec![
                "agent_agent_swarm_%",
                "agent_house_pulse",
                "agent_custom_1%",
                "agent_exact_%",
            ]
        );
    }
}
