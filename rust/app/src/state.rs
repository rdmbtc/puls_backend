use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sqlx::postgres::PgPool;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, Semaphore, broadcast};

use crate::cache::{PulsCache, TtlCache, ValkeyCache};
use crate::db;
use crate::express_helpers::v8_num;
use crate::reqwest;

/// Canonical event names matching `lib/events.js`.
#[allow(dead_code)]
pub mod events {
    pub const TRADE_CREATED: &str = "trade:created";
    pub const TRADE_COMPLETE: &str = "trade:complete";
    pub const TRADE_FAILED: &str = "trade:failed";

    pub const MARKET_CREATED: &str = "market:created";
    pub const MARKET_ACTIVATED: &str = "market:activated";
    pub const MARKET_RESOLVED: &str = "market:resolved";
    pub const MARKET_ARCHIVED: &str = "market:archived";

    pub const WALLET_CREATED: &str = "wallet:created";
    pub const WALLET_BALANCE_CHANGED: &str = "wallet:balance_changed";

    pub const SIGNAL_PUBLISHED: &str = "signal:published";
    pub const SIGNAL_UNLOCKED: &str = "signal:unlocked";
    pub const SIGNAL_ARCHIVED: &str = "signal:archived";

    pub const ORDER_LIMIT_PLACED: &str = "order:limit_placed";
    pub const ORDER_LIMIT_FILLED: &str = "order:limit_filled";
    pub const ORDER_LIMIT_CANCELLED: &str = "order:limit_cancelled";

    pub const COMMENT_CREATED: &str = "comment:created";
    pub const BLOG_PUBLISHED: &str = "blog:published";
    pub const NOTIFICATION_CREATED: &str = "notification:created";
}

#[derive(Clone, Debug)]
pub struct BusEvent {
    pub event: &'static str,
    pub payload: Value,
}

/// Result of one rate-limit check, shaped to emit `express-rate-limit` `standardHeaders: true`.
#[derive(Clone, Debug)]
pub struct RateLimitDecision {
    pub allowed: bool,
    pub limit: u32,
    pub remaining: u32,
    pub reset_secs: u64,
    pub window_secs: u64,
    pub message_error: &'static str,
}

struct WindowBucket {
    count: u32,
    window_start: Instant,
}

/// Fixed-window rate limiter matching `express-rate-limit` `MemoryStore` + `standardHeaders: true`.
pub struct FixedRateLimiter {
    max_requests: u32,
    window: Duration,
    message_error: &'static str,
    buckets: Mutex<HashMap<String, WindowBucket>>,
}

impl FixedRateLimiter {
    pub fn new(max_requests: u32, window: Duration, message_error: &'static str) -> Self {
        Self {
            max_requests,
            window,
            message_error,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, client_key: &str) -> RateLimitDecision {
        let now = Instant::now();
        let mut guard = self.buckets.lock().expect("rate limiter mutex poisoned");
        if guard.len() > 10_000 {
            guard.retain(|_, b| now.duration_since(b.window_start) < self.window);
        }

        let bucket = guard
            .entry(client_key.to_string())
            .or_insert_with(|| WindowBucket {
                count: 0,
                window_start: now,
            });

        let elapsed = now.duration_since(bucket.window_start);
        if elapsed >= self.window {
            bucket.count = 0;
            bucket.window_start = now;
        }

        bucket.count = bucket.count.saturating_add(1);
        let allowed = bucket.count <= self.max_requests;
        let remaining = self.max_requests.saturating_sub(bucket.count);
        let window_secs = self.window.as_secs().max(1);
        let rem_dur = self
            .window
            .saturating_sub(now.duration_since(bucket.window_start));
        let reset_secs = rem_dur
            .as_millis()
            .div_ceil(1000)
            .clamp(1, window_secs as u128) as u64;

        RateLimitDecision {
            allowed,
            limit: self.max_requests,
            remaining,
            reset_secs,
            window_secs,
            message_error: self.message_error,
        }
    }
}

pub struct RateLimiters {
    pub general: FixedRateLimiter,
    pub strict: FixedRateLimiter,
    pub trade: FixedRateLimiter,
    pub activate: FixedRateLimiter,
    pub rpc: FixedRateLimiter,
    pub demo: FixedRateLimiter,
}

impl RateLimiters {
    pub fn from_env() -> Self {
        let env_u32 = |k: &str, default: u32| -> u32 {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n > 0)
                .unwrap_or(default)
        };
        let win = Duration::from_secs(60);
        Self {
            general: FixedRateLimiter::new(
                env_u32("RATE_LIMIT_GENERAL", 300),
                win,
                "Too many requests. Please slow down.",
            ),
            strict: FixedRateLimiter::new(
                env_u32("RATE_LIMIT_STRICT", 30),
                win,
                "Too many requests for this action. Please slow down.",
            ),
            trade: FixedRateLimiter::new(
                env_u32("RATE_LIMIT_TRADE", 600),
                win,
                "Too many trade requests. Please slow down.",
            ),
            activate: FixedRateLimiter::new(
                env_u32("RATE_LIMIT_ACTIVATE", 10),
                win,
                "Too many market activations. Please slow down.",
            ),
            rpc: FixedRateLimiter::new(
                env_u32("RATE_LIMIT_RPC", 120),
                win,
                "Too many RPC requests from this IP. Please try again later.",
            ),
            demo: FixedRateLimiter::new(
                env_u32("RATE_LIMIT_DEMO", 10),
                win,
                "Rate limit exceeded for demo execution. Please try again shortly.",
            ),
        }
    }
}

/// Circuit breaker matching `circleBreaker` in `server.js` (opens 60s after 5 consecutive failures).
pub struct CircuitBreaker {
    failures: AtomicU32,
    open_until_ms: AtomicI64,
}

impl CircuitBreaker {
    pub fn new() -> Self {
        Self {
            failures: AtomicU32::new(0),
            open_until_ms: AtomicI64::new(0),
        }
    }

    pub fn record(&self) {
        let count = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if count >= 5 {
            let until = epoch_ms() + 60_000;
            self.open_until_ms.store(until, Ordering::Relaxed);
        }
    }

    pub fn reset(&self) {
        self.failures.store(0, Ordering::Relaxed);
        self.open_until_ms.store(0, Ordering::Relaxed);
    }

    pub fn is_open(&self) -> bool {
        epoch_ms() < self.open_until_ms.load(Ordering::Relaxed)
    }

    pub fn failures(&self) -> u32 {
        self.failures.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct AgentMetrics {
    pub last_action_at: Option<String>,
    pub trades: u64,
    pub x402: u64,
    pub comments: u64,
    pub signals: u64,
    pub has_recorded_activity: bool,
}

impl AgentMetrics {
    /// Used by `/api/health` (`agents: globalThis.__pulsMetrics || {}`).
    pub fn raw_map_json(&self) -> Value {
        if !self.has_recorded_activity {
            return json!({});
        }
        json!({
            "lastActionAt": self.last_action_at,
            "trades": self.trades,
            "x402": self.x402,
            "comments": self.comments,
            "signals": self.signals,
        })
    }
}

#[derive(Clone, Debug)]
pub struct LlmProvider {
    pub url: String,
    pub key: String,
    pub model: String,
    pub format: String,
}

#[derive(Clone)]
pub struct JwksCacheEntry {
    pub fetched_at: Instant,
    pub keys: Vec<Value>,
}

/// Central shared application state for the pure-Rust Puls backend.
pub struct AppState {
    pub start_time: Instant,
    pub env_name: String,
    pub pg: Option<PgPool>,
    pub valkey: ValkeyCache,
    pub puls_cache: Arc<PulsCache>,
    pub http: reqwest::Client,
    pub event_tx: broadcast::Sender<BusEvent>,
    pub limiters: RateLimiters,
    pub market_info_cache: TtlCache,
    pub allowance_cache: TtlCache,
    pub balance_cache: TtlCache,
    pub rpc_cache: TtlCache,
    pub portfolio_cache: TtlCache,
    pub market_comments_cache: TtlCache,
    pub insight_cache: TtlCache,
    pub leaderboard_cache: TtlCache,
    pub jwks_cache: RwLock<Option<JwksCacheEntry>>,
    pub circle_breaker: CircuitBreaker,
    pub llm_providers: Vec<LlmProvider>,
    pub llm_heavy_providers: Vec<LlmProvider>,
    pub llm_rr: AtomicUsize,
    pub llm_cooldowns: RwLock<HashMap<String, i64>>,
    pub metrics: RwLock<AgentMetrics>,
    pub topups_today_usdc: Mutex<(String, f64)>,
    pub topup_daily_cap_usdc: f64,
    pub wallet_account_type: String,
    pub circle_session_ready: bool,
    pub socket_io: RwLock<Option<socketioxide::SocketIo>>,
    pub circle_public_key: RwLock<Option<String>>,
    pub circle_wallet_set_id: RwLock<Option<String>>,
    pub circle_semaphore: Semaphore,
    pub wallet_creating: AsyncMutex<HashSet<String>>,
    pub deploy_lock: AsyncMutex<()>,
    pub wallet_addr_cache: TtlCache,
    pub x402_supported_cache: TtlCache,
    pub gamma_cache: RwLock<HashMap<String, (Instant, Value)>>,
    pub activity_agg_cache: TtlCache,
    pub circle_webhook_keys: RwLock<HashMap<String, Vec<u8>>>,
    pub processed_notifications: Mutex<VecDeque<String>>,
    pub morse: crate::morse::MorseProofService,
    pub registered_agents: RwLock<HashSet<String>>,
    pub agent_token_ids: RwLock<HashMap<String, String>>,
    pub agent_rep_counts: RwLock<HashMap<String, u64>>,
    pub agent_strategies: AsyncRwLock<HashMap<String, String>>,
    pub news_candidates: AsyncRwLock<Vec<Value>>,
    pub brier_history: RwLock<HashMap<String, Vec<(f64, bool)>>>,
}

impl AppState {
    pub async fn from_env() -> Arc<Self> {
        let env_name = std::env::var("NODE_ENV")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if std::env::var("DYNO").is_ok() {
                    "production".to_string()
                } else {
                    "development".to_string()
                }
            });

        let (pg, valkey) = tokio::join!(db::connect_from_env(), ValkeyCache::from_env());

        let puls_cache = Arc::new(PulsCache::new());
        puls_cache.hydrate(pg.as_ref()).await;

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(16)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let (event_tx, _) = broadcast::channel(512);

        let topup_daily_cap_usdc = std::env::var("AGENT_TOPUP_DAILY_CAP_USDC")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(60.0);

        let wallet_account_type = match std::env::var("WALLET_ACCOUNT_TYPE")
            .unwrap_or_else(|_| "SCA".to_string())
            .trim()
            .to_uppercase()
            .as_str()
        {
            "EOA" => "EOA".to_string(),
            _ => "SCA".to_string(),
        };

        let circle_session_ready = detect_circle_cli_session();
        let llm_providers = build_llm_providers("AGENT_LLM", "AGENT_MODEL");
        let llm_heavy_providers = build_llm_providers("AGENT_HEAVY", "AGENT_HEAVY_MODEL");

        let state = Arc::new(Self {
            start_time: Instant::now(),
            env_name,
            pg,
            valkey,
            puls_cache,
            http,
            event_tx,
            limiters: RateLimiters::from_env(),
            market_info_cache: TtlCache::new(Duration::from_secs(120), 2000),
            allowance_cache: TtlCache::new(Duration::from_secs(20), 2000),
            balance_cache: TtlCache::new(Duration::from_secs(10), 500),
            rpc_cache: TtlCache::new(Duration::from_secs(15), 500),
            portfolio_cache: TtlCache::new(Duration::from_secs(12), 500),
            market_comments_cache: TtlCache::new(Duration::from_secs(300), 20),
            insight_cache: TtlCache::new(Duration::from_secs(30), 100),
            leaderboard_cache: TtlCache::new(Duration::from_secs(30), 50),
            jwks_cache: RwLock::new(None),
            circle_breaker: CircuitBreaker::new(),
            llm_providers,
            llm_heavy_providers,
            llm_rr: AtomicUsize::new(0),
            llm_cooldowns: RwLock::new(HashMap::new()),
            metrics: RwLock::new(AgentMetrics::default()),
            topups_today_usdc: Mutex::new((utc_day_key(), 0.0)),
            topup_daily_cap_usdc,
            wallet_account_type,
            circle_session_ready,
            socket_io: RwLock::new(None),
            circle_public_key: RwLock::new(None),
            circle_wallet_set_id: RwLock::new(
                std::env::var("WALLET_SET_ID")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            ),
            circle_semaphore: Semaphore::new(2),
            wallet_creating: AsyncMutex::new(HashSet::new()),
            deploy_lock: AsyncMutex::new(()),
            wallet_addr_cache: TtlCache::new(Duration::from_secs(300), 1000),
            x402_supported_cache: TtlCache::new(Duration::from_secs(600), 10),
            gamma_cache: RwLock::new(HashMap::new()),
            activity_agg_cache: TtlCache::new(Duration::from_secs(120), 5),
            circle_webhook_keys: RwLock::new(HashMap::new()),
            processed_notifications: Mutex::new(VecDeque::new()),
            morse: crate::morse::MorseProofService::from_env(),
            registered_agents: RwLock::new(HashSet::new()),
            agent_token_ids: RwLock::new(HashMap::new()),
            agent_rep_counts: RwLock::new(HashMap::new()),
            agent_strategies: AsyncRwLock::new(HashMap::new()),
            news_candidates: AsyncRwLock::new(Vec::new()),
            brier_history: RwLock::new(HashMap::new()),
        });

        spawn_background_maintenance(Arc::clone(&state));
        state
    }

    pub fn emit_event(&self, event: &'static str, payload: Value) {
        self.puls_cache.apply_event(event, &payload);
        let _ = self.event_tx.send(BusEvent { event, payload });
    }

    pub fn record_agent_action(&self, trades: u64, x402: u64, comments: u64, signals: u64) {
        let ts = chrono::Utc::now().to_rfc3339();
        let mut g = self.metrics.write().expect("metrics rwlock poisoned");
        g.trades = g.trades.saturating_add(trades);
        g.x402 = g.x402.saturating_add(x402);
        g.comments = g.comments.saturating_add(comments);
        g.signals = g.signals.saturating_add(signals);
        g.last_action_at = Some(ts);
        g.has_recorded_activity = true;
    }

    pub fn record_brier_sample(&self, agent_key: &str, pred_prob: f64, outcome_yes: bool) {
        let mut guard = self.brier_history.write().expect("brier rwlock poisoned");
        let list = guard.entry(agent_key.to_string()).or_default();
        list.push((pred_prob.clamp(0.01, 0.99), outcome_yes));
        if list.len() > 200 {
            let drain = list.len() - 200;
            list.drain(0..drain);
        }
    }

    pub fn get_brier_samples(&self, agent_key: &str) -> Vec<(f64, bool)> {
        self.brier_history
            .read()
            .expect("brier rwlock poisoned")
            .get(agent_key)
            .cloned()
            .unwrap_or_default()
    }

    /// Multi-provider LLM completion with per-key round-robin & cooldown failover.
    pub async fn llm_complete(
        &self,
        messages: &[Value],
        prefer_heavy: bool,
    ) -> Result<String, String> {
        let mut primary: Vec<&LlmProvider> = Vec::new();
        let mut fallback: Vec<&LlmProvider> = Vec::new();
        let source_lists = if prefer_heavy {
            [&self.llm_heavy_providers, &self.llm_providers]
        } else {
            [&self.llm_providers, &self.llm_heavy_providers]
        };

        // Partition fast Otari/primary providers vs legacy fallbacks so Otari keys
        // rotate fairly via AtomicUsize while always remaining ahead of fallbacks.
        for prov in source_lists[0] {
            if prov.url.contains("api.otari.ai") {
                primary.push(prov);
            } else {
                fallback.push(prov);
            }
        }
        for prov in source_lists[1] {
            if prov.url.contains("api.otari.ai") {
                if !primary
                    .iter()
                    .any(|p| p.key == prov.key && p.model == prov.model)
                {
                    primary.push(prov);
                }
            } else if !fallback
                .iter()
                .any(|p| p.key == prov.key && p.model == prov.model && p.url == prov.url)
            {
                fallback.push(prov);
            }
        }

        let mut candidates: Vec<&LlmProvider> = Vec::with_capacity(primary.len() + fallback.len());
        if !primary.is_empty() {
            let offset = self.llm_rr.fetch_add(1, Ordering::Relaxed) % primary.len();
            candidates.extend_from_slice(&primary[offset..]);
            candidates.extend_from_slice(&primary[..offset]);
        }
        candidates.extend(fallback);

        if candidates.is_empty() {
            return Err("No AI LLM providers configured (set OTARI_API_KEYS or AGENT_LLM_URL / AGENT_LLM_KEY / AGENT_LLM_MODEL)".to_string());
        }

        let now = epoch_ms();
        let mut last_err = "LLM request failed".to_string();

        for prov in candidates {
            let cd_key = format!(
                "{}::{}::{}",
                prov.url,
                prov.model,
                &prov.key[..prov.key.len().min(20)]
            );
            let on_cooldown = self
                .llm_cooldowns
                .read()
                .expect("llm_cooldowns rwlock poisoned")
                .get(&cd_key)
                .is_some_and(|&until| until > now);
            if on_cooldown {
                continue;
            }

            let resp = match prov.format.as_str() {
                "gemini" => {
                    let sys_text: Vec<&str> = messages
                        .iter()
                        .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
                        .filter_map(|m| m.get("content").and_then(Value::as_str))
                        .collect();
                    let contents: Vec<Value> = messages
                        .iter()
                        .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
                        .map(|m| {
                            let role = if m.get("role").and_then(Value::as_str) == Some("assistant")
                            {
                                "model"
                            } else {
                                "user"
                            };
                            let text = m.get("content").and_then(Value::as_str).unwrap_or("");
                            json!({ "role": role, "parts": [{ "text": text }] })
                        })
                        .collect();
                    let mut body = json!({ "contents": contents });
                    if !sys_text.is_empty() {
                        body["systemInstruction"] =
                            json!({ "parts": [{ "text": sys_text.join("\n") }] });
                    }
                    let mut endpoint = prov.url.trim_end_matches('/').to_string();
                    if !endpoint.contains(":generateContent") {
                        endpoint = format!("{endpoint}/models/{}:generateContent", prov.model);
                    }
                    let url = if endpoint.contains("key=") {
                        endpoint
                    } else {
                        let sep = if endpoint.contains('?') { '&' } else { '?' };
                        format!("{endpoint}{sep}key={}", prov.key)
                    };
                    self.http
                        .post(&url)
                        .timeout(Duration::from_secs(15))
                        .json(&body)
                        .send()
                        .await
                }
                _ => {
                    let body = json!({
                        "model": prov.model,
                        "messages": messages,
                        "temperature": 0.4,
                    });
                    self.http
                        .post(&prov.url)
                        .timeout(Duration::from_secs(16))
                        .bearer_auth(&prov.key)
                        .json(&body)
                        .send()
                        .await
                }
            };

            match resp {
                Ok(r) if r.status().is_success() => {
                    if let Ok(j) = r.json::<Value>().await {
                        let text = j
                            .get("choices")
                            .and_then(|c| c.get(0))
                            .and_then(|m| m.get("message"))
                            .and_then(|m| m.get("content"))
                            .and_then(Value::as_str)
                            .or_else(|| {
                                j.get("candidates")
                                    .and_then(|c| c.get(0))
                                    .and_then(|c| c.get("content"))
                                    .and_then(|c| c.get("parts"))
                                    .and_then(|p| p.get(0))
                                    .and_then(|p| p.get("text"))
                                    .and_then(Value::as_str)
                            })
                            .or_else(|| {
                                j.get("message")
                                    .and_then(|m| m.get("content"))
                                    .and_then(Value::as_str)
                            })
                            .or_else(|| j.get("text").and_then(Value::as_str));
                        if let Some(t) = text
                            && !t.trim().is_empty()
                        {
                            return Ok(t.to_string());
                        }
                        last_err = "Empty LLM content".to_string();
                    }
                }
                Ok(r) => {
                    let status = r.status().as_u16();
                    let err_txt = r.text().await.unwrap_or_default();
                    last_err = format!("LLM HTTP {status}: {}", &err_txt[..err_txt.len().min(200)]);
                    let cd_ms = if status == 401 || status == 403 || status == 404 {
                        180_000
                    } else if status == 429 || status >= 500 {
                        45_000
                    } else {
                        15_000
                    };
                    self.llm_cooldowns
                        .write()
                        .expect("llm_cooldowns rwlock poisoned")
                        .insert(cd_key, epoch_ms() + cd_ms);
                }
                Err(e) => {
                    last_err = e.to_string();
                    self.llm_cooldowns
                        .write()
                        .expect("llm_cooldowns rwlock poisoned")
                        .insert(cd_key, epoch_ms() + 30_000);
                }
            }
        }
        Err(last_err)
    }

    pub fn format_for_app(text: &str) -> String {
        text.replace("**", "*").trim().to_string()
    }

    pub fn parse_llm_json(raw: &str) -> Value {
        let trimmed = raw.trim();
        if let Ok(v) = serde_json::from_str::<Value>(trimmed)
            && v.is_object()
        {
            return v;
        }
        if let (Some(s), Some(e)) = (trimmed.find('{'), trimmed.rfind('}'))
            && e > s
            && let Ok(v) = serde_json::from_str::<Value>(&trimmed[s..=e])
        {
            return v;
        }
        json!({})
    }

    pub fn agent_stack_status(&self) -> Value {
        let keys: Vec<String> = std::env::var("CIRCLE_AGENT_WALLETS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let chain = std::env::var("CIRCLE_AGENT_CHAIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "ARC-TESTNET".to_string());

        let agents: Vec<Value> = keys
            .into_iter()
            .map(|k| {
                let env_key = format!("CIRCLE_AGENT_WALLET_ADDRESS_{}", k.to_uppercase());
                let address = std::env::var(&env_key)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                json!({
                    "key": k,
                    "address": address,
                    "enabled": true,
                })
            })
            .collect();

        let session = if self.circle_session_ready {
            "ready"
        } else if std::env::var("CIRCLE_AGENT_SESSION_B64")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        {
            "pending-materialize"
        } else {
            "local-disk"
        };

        let topups = {
            let mut g = self.topups_today_usdc.lock().expect("topup mutex poisoned");
            let today = utc_day_key();
            if g.0 != today {
                g.0 = today;
                g.1 = 0.0;
            }
            g.1
        };

        json!({
            "chain": chain,
            "agents": agents,
            "session": session,
            "topupsTodayUsdc": v8_num(topups),
            "topupDailyCapUsdc": v8_num(self.topup_daily_cap_usdc),
        })
    }
}

fn spawn_background_maintenance(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(300));
        interval.tick().await; // skip immediate first tick
        loop {
            interval.tick().await;
            state.rpc_cache.clear_if_over(300).await;
            state.balance_cache.clear_if_over(150).await;
            state.insight_cache.clear_if_over(50).await;
            state.leaderboard_cache.clear_if_over(20).await;
        }
    });
}

fn detect_circle_cli_session() -> bool {
    if std::env::var("CIRCLE_AGENT_SESSION_B64")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    let cli_home = std::env::var("CIRCLE_CLI_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("USERPROFILE")
                .or_else(|_| std::env::var("HOME"))
                .ok()
                .map(|h| PathBuf::from(h).join(".circle-cli"))
        });
    cli_home
        .map(|h| {
            h.join("profiles")
                .join("agent")
                .join("session.json")
                .exists()
        })
        .unwrap_or(false)
}

fn parse_otari_key_list(raw: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for part in raw.split([',', '\n', ' ', ';']) {
        let trimmed = part.trim();
        if !trimmed.is_empty() && !keys.contains(&trimmed.to_string()) {
            keys.push(trimmed.to_string());
        }
    }
    keys
}

fn build_otari_providers(is_heavy: bool) -> Vec<LlmProvider> {
    let mut keys = Vec::new();
    if let Ok(multi) = std::env::var("OTARI_API_KEYS") {
        for k in parse_otari_key_list(&multi) {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
    }
    for idx in 1..=20 {
        let var_name = if idx == 1 {
            "OTARI_API_KEY".to_string()
        } else {
            format!("OTARI_API_KEY_{idx}")
        };
        if let Ok(k) = std::env::var(&var_name) {
            let trimmed = k.trim();
            if !trimmed.is_empty() && !keys.contains(&trimmed.to_string()) {
                keys.push(trimmed.to_string());
            }
        }
    }
    if keys.is_empty() {
        return Vec::new();
    }
    let url = std::env::var("OTARI_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "https://api.otari.ai/api/v1/chat/completions".to_string());
    let model = if is_heavy {
        std::env::var("OTARI_HEAVY_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("OTARI_MODEL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| "deepseek/deepseek-v4.1-flash-1017".to_string())
    } else {
        std::env::var("OTARI_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "deepseek/deepseek-v4.1-flash-1017-fast".to_string())
    };
    keys.into_iter()
        .map(|key| LlmProvider {
            url: url.clone(),
            key,
            model: model.clone(),
            format: "openai".to_string(),
        })
        .collect()
}

fn build_llm_providers(base: &str, model_base: &str) -> Vec<LlmProvider> {
    let mut list = build_otari_providers(base == "AGENT_HEAVY");
    for idx in 1..=100 {
        let sfx = if idx == 1 {
            String::new()
        } else {
            format!("_{idx}")
        };
        let mut url = std::env::var(format!("{base}_URL{sfx}"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let key = std::env::var(format!("{base}_KEY{sfx}"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let model = std::env::var(format!("{model_base}{sfx}"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var(format!("{base}_MODEL{sfx}")).ok())
            .unwrap_or_default()
            .trim()
            .to_string();

        if url.is_empty() || key.is_empty() || model.is_empty() {
            continue;
        }

        let explicit_fmt = std::env::var(format!("{base}_FORMAT{sfx}"))
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let lower_url = url.to_lowercase();
        let format = if !explicit_fmt.is_empty() {
            explicit_fmt
        } else if lower_url.contains("generativelanguage.googleapis.com") {
            "gemini".to_string()
        } else if lower_url.contains("api.cohere.com") {
            "cohere".to_string()
        } else if lower_url.contains("//ollama.com") || lower_url.contains("//api.ollama.com") {
            "ollama".to_string()
        } else {
            "openai".to_string()
        };

        if format == "openai"
            && !lower_url.ends_with("/completions")
            && !lower_url.ends_with("/completions/")
            && !lower_url.ends_with("/chat/completions")
            && !lower_url.ends_with("/chat/completions/")
        {
            url = format!("{}/chat/completions", url.trim_end_matches('/'));
        }

        list.push(LlmProvider {
            url,
            key,
            model,
            format,
        });
    }
    list
}

/// Port of `lib/background.js` `backgroundEnabled()`.
#[allow(dead_code)]
pub fn background_enabled() -> bool {
    let split = std::env::var("WORKER_SPLIT")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("true");
    if !split {
        return true;
    }
    let dyno = std::env::var("DYNO").unwrap_or_default();
    if dyno.is_empty() || dyno.starts_with("worker") {
        return true;
    }
    !dyno.starts_with("web")
}

pub fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn utc_day_key() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otari_key_list_splits_dedupes_and_trims() {
        let parsed = parse_otari_key_list(" k1, k2 ; k1 \n k3 ");
        assert_eq!(parsed, vec!["k1", "k2", "k3"]);
    }

    #[tokio::test]
    async fn record_agent_action_updates_metrics_and_timestamp() {
        let st = AppState::from_env().await;
        st.record_agent_action(2, 1, 3, 1);
        let g = st.metrics.read().unwrap();
        assert!(g.has_recorded_activity);
        assert!(g.last_action_at.is_some());
        assert_eq!(g.trades, 2);
        assert_eq!(g.x402, 1);
        assert_eq!(g.comments, 3);
        assert_eq!(g.signals, 1);
    }
}
