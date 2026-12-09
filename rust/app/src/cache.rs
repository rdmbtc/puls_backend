use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::postgres::PgPool;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock as AsyncRwLock};
use tracing::{info, warn};

use crate::db;
use crate::state::events;

const DEFAULT_TRADES_CAP: usize = 5000;
const DEFAULT_NOTIF_PER_USER: usize = 50;
const L1_MEM_TTL_SECS: u64 = 15;
const L1_MEM_CAP: usize = 500;

struct LruMap {
    cap: usize,
    order: VecDeque<String>,
    map: HashMap<String, Value>,
}

impl LruMap {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    fn set(&mut self, key: String, val: Value) {
        if self.map.contains_key(&key) {
            self.order.retain(|k| k != &key);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
        while self.map.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
    }

    fn values(&self) -> Vec<Value> {
        self.order
            .iter()
            .filter_map(|k| self.map.get(k).cloned())
            .collect()
    }

    fn len(&self) -> usize {
        self.map.len()
    }
}

struct PulsCacheInner {
    markets: HashMap<String, Value>,
    markets_by_contract: HashMap<String, String>,
    wallets: HashMap<String, Value>,
    wallets_by_address: HashMap<String, String>,
    signals: HashMap<String, Value>,
    trades: LruMap,
    limit_orders: HashMap<String, Value>,
    notifications: HashMap<String, VecDeque<Value>>,
    notif_per_user: usize,
    hydrated: bool,
}

impl PulsCacheInner {
    fn index_market(&mut self, m: Value) {
        let Some(slug) = m.get("slug").and_then(Value::as_str).map(str::to_string) else {
            return;
        };
        if let Some(addr) = m.get("contract_address").and_then(Value::as_str) {
            self.markets_by_contract
                .insert(addr.to_lowercase(), slug.clone());
        }
        self.markets.insert(slug, m);
    }

    fn index_wallet(&mut self, w: Value) {
        let Some(user_id) = w.get("user_id").and_then(Value::as_str).map(str::to_string) else {
            return;
        };
        if let Some(addr) = w.get("address").and_then(Value::as_str) {
            self.wallets_by_address
                .insert(addr.to_lowercase(), user_id.clone());
        }
        self.wallets.insert(user_id, w);
    }

    fn upsert_trade(&mut self, t: Value) {
        let key = t
            .get("id")
            .and_then(value_to_key)
            .or_else(|| t.get("tx_id").and_then(value_to_key));
        if let Some(k) = key {
            self.trades.set(k, t);
        }
    }
}

fn value_to_key(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Port of `lib/cache.js` (`PulsCache`) backed by `std::sync::RwLock`.
/// Never hold a guard across an `.await` boundary.
pub struct PulsCache {
    inner: RwLock<PulsCacheInner>,
}

impl PulsCache {
    pub fn new() -> Self {
        let trades_cap = std::env::var("CACHE_TRADES_CAP")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_TRADES_CAP);
        let notif_cap = std::env::var("CACHE_NOTIF_PER_USER")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_NOTIF_PER_USER);

        Self {
            inner: RwLock::new(PulsCacheInner {
                markets: HashMap::new(),
                markets_by_contract: HashMap::new(),
                wallets: HashMap::new(),
                wallets_by_address: HashMap::new(),
                signals: HashMap::new(),
                trades: LruMap::new(trades_cap),
                limit_orders: HashMap::new(),
                notifications: HashMap::new(),
                notif_per_user: notif_cap,
                hydrated: false,
            }),
        }
    }

    /// Hydrate hot tables once at startup from `PgPool` (or mark empty hydrated if absent).
    pub async fn hydrate(&self, pg: Option<&PgPool>) {
        let t0 = Instant::now();
        if let Some(pool) = pg {
            let trades_cap = {
                let g = self.inner.read().expect("cache rwlock poisoned");
                g.trades.cap as i64
            };
            let (mkts, wals, sigs, trds, ords) = tokio::join!(
                db::fetch_deployed_markets(pool),
                db::fetch_wallets(pool),
                db::fetch_published_signals(pool),
                db::fetch_recent_trades(pool, trades_cap),
                db::fetch_pending_limit_orders(pool),
            );

            let mut g = self.inner.write().expect("cache rwlock poisoned");
            match mkts {
                Ok(rows) => {
                    for m in rows {
                        g.index_market(m);
                    }
                }
                Err(e) => warn!("[cache] markets hydrate failed: {e}"),
            }
            match wals {
                Ok(rows) => {
                    for w in rows {
                        g.index_wallet(w);
                    }
                }
                Err(e) => warn!("[cache] wallets hydrate failed: {e}"),
            }
            match sigs {
                Ok(rows) => {
                    for s in rows {
                        if let Some(id) = s.get("id").and_then(value_to_key) {
                            g.signals.insert(id, s);
                        }
                    }
                }
                Err(e) => warn!("[cache] signals hydrate failed: {e}"),
            }
            match trds {
                Ok(rows) => {
                    for t in rows.into_iter().rev() {
                        g.upsert_trade(t);
                    }
                }
                Err(e) => warn!("[cache] trades hydrate failed: {e}"),
            }
            match ords {
                Ok(rows) => {
                    for o in rows {
                        if let Some(id) = o.get("id").and_then(value_to_key) {
                            g.limit_orders.insert(id, o);
                        }
                    }
                }
                Err(e) => warn!("[cache] limitOrders hydrate failed: {e}"),
            }
            g.hydrated = true;
            info!(
                "[cache] hydrated in {}ms: {} markets, {} wallets, {} signals, {} trades, {} pending limit orders",
                t0.elapsed().as_millis(),
                g.markets.len(),
                g.wallets.len(),
                g.signals.len(),
                g.trades.len(),
                g.limit_orders.len()
            );
        } else {
            let mut g = self.inner.write().expect("cache rwlock poisoned");
            g.hydrated = true;
            info!("[cache] hydrated in 0ms (no PostgreSQL configured; empty cache)");
        }
    }

    pub fn market_by_slug(&self, slug: &str) -> Option<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        g.markets.get(slug).cloned()
    }

    pub fn market_by_contract(&self, addr: &str) -> Option<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        let slug = g.markets_by_contract.get(&addr.to_lowercase())?;
        g.markets.get(slug).cloned()
    }

    pub fn all_markets(&self) -> Vec<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        g.markets.values().cloned().collect()
    }

    pub fn wallet_by_user(&self, user_id: &str) -> Option<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        g.wallets.get(user_id).cloned()
    }

    pub fn published_signals(&self) -> Vec<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        g.signals.values().cloned().collect()
    }

    pub fn recent_trades(&self, n: usize) -> Vec<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        let all = g.trades.values();
        let skip = all.len().saturating_sub(n);
        all.into_iter().skip(skip).collect()
    }

    pub fn notifications_for(&self, user_id: &str, n: usize) -> Vec<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        let Some(buf) = g.notifications.get(user_id) else {
            return Vec::new();
        };
        let skip = buf.len().saturating_sub(n);
        buf.iter().skip(skip).cloned().collect()
    }

    pub fn pending_limit_orders(&self) -> Vec<Value> {
        let g = self.inner.read().expect("cache rwlock poisoned");
        g.limit_orders.values().cloned().collect()
    }

    pub fn apply_event(&self, event: &str, payload: &Value) {
        let mut g = self.inner.write().expect("cache rwlock poisoned");
        match event {
            events::TRADE_CREATED | events::TRADE_COMPLETE | events::TRADE_FAILED => {
                g.upsert_trade(payload.clone());
            }
            events::MARKET_CREATED | events::MARKET_ACTIVATED => {
                g.index_market(payload.clone());
            }
            events::MARKET_RESOLVED => {
                if let Some(slug) = payload.get("slug").and_then(Value::as_str)
                    && let Some(m) = g.markets.get_mut(slug)
                    && let Some(obj) = m.as_object_mut()
                {
                    obj.insert("resolved".to_string(), Value::Bool(true));
                    if let Some(out) = payload.get("outcome").cloned() {
                        obj.insert("outcome".to_string(), out);
                    }
                }
            }
            events::MARKET_ARCHIVED => {
                if let Some(slug) = payload.get("slug").and_then(Value::as_str)
                    && let Some(m) = g.markets.get_mut(slug)
                    && let Some(obj) = m.as_object_mut()
                {
                    obj.insert("archived".to_string(), Value::Bool(true));
                }
            }
            events::WALLET_CREATED => g.index_wallet(payload.clone()),
            events::WALLET_BALANCE_CHANGED => {
                let uid = payload
                    .get("userId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        payload
                            .get("address")
                            .and_then(Value::as_str)
                            .and_then(|a| g.wallets_by_address.get(&a.to_lowercase()).cloned())
                    });
                if let Some(u) = uid
                    && let Some(w) = g.wallets.get_mut(&u)
                    && let Some(obj) = w.as_object_mut()
                    && let Some(bal) = payload.get("balance")
                {
                    let bal_str = match bal {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    obj.insert("last_balance".to_string(), Value::String(bal_str));
                }
            }
            events::SIGNAL_PUBLISHED => {
                if payload.get("status").and_then(Value::as_str) == Some("published")
                    && let Some(id) = payload.get("id").and_then(value_to_key)
                {
                    g.signals.insert(id, payload.clone());
                }
            }
            events::SIGNAL_ARCHIVED => {
                if let Some(id) = payload.get("id").and_then(value_to_key) {
                    g.signals.remove(&id);
                }
            }
            events::ORDER_LIMIT_PLACED => {
                if payload.get("status").and_then(Value::as_str) == Some("PENDING")
                    && let Some(id) = payload.get("id").and_then(value_to_key)
                {
                    g.limit_orders.insert(id, payload.clone());
                }
            }
            events::ORDER_LIMIT_FILLED | events::ORDER_LIMIT_CANCELLED => {
                if let Some(id) = payload.get("id").and_then(value_to_key) {
                    g.limit_orders.remove(&id);
                }
            }
            events::NOTIFICATION_CREATED => {
                if let Some(uid) = payload.get("user_id").and_then(Value::as_str) {
                    let cap = g.notif_per_user;
                    let buf = g.notifications.entry(uid.to_string()).or_default();
                    buf.push_back(payload.clone());
                    while buf.len() > cap {
                        buf.pop_front();
                    }
                }
            }
            _ => {}
        }
    }

    pub fn stats(&self) -> Value {
        let g = self.inner.read().expect("cache rwlock poisoned");
        json!({
            "hydrated": g.hydrated,
            "markets": g.markets.len(),
            "wallets": g.wallets.len(),
            "signals": g.signals.len(),
            "trades": g.trades.len(),
            "limitOrders": g.limit_orders.len(),
            "notificationUsers": g.notifications.len(),
        })
    }
}

/// Generic bounded TTL cache with optional single-flight deduplication (`market_info_cache`, `allowance_cache`).
pub struct TtlCache {
    ttl: Duration,
    cap: usize,
    entries: AsyncRwLock<HashMap<String, (Instant, Value)>>,
    in_flight: AsyncMutex<HashMap<String, Arc<Notify>>>,
}

impl TtlCache {
    pub fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            ttl,
            cap: cap.max(1),
            entries: AsyncRwLock::new(HashMap::new()),
            in_flight: AsyncMutex::new(HashMap::new()),
        }
    }

    pub async fn get(&self, key: &str) -> Option<Value> {
        let now = Instant::now();
        let g = self.entries.read().await;
        let (ts, val) = g.get(key)?;
        if now.duration_since(*ts) < self.ttl {
            Some(val.clone())
        } else {
            None
        }
    }

    pub async fn set(&self, key: String, val: Value) {
        let mut g = self.entries.write().await;
        if g.len() >= self.cap && !g.contains_key(&key) {
            let now = Instant::now();
            g.retain(|_, (ts, _)| now.duration_since(*ts) < self.ttl);
            if g.len() >= self.cap
                && let Some(first_key) = g.keys().next().cloned()
            {
                g.remove(&first_key);
            }
        }
        g.insert(key, (Instant::now(), val));
    }

    pub async fn clear_if_over(&self, threshold: usize) {
        let mut g = self.entries.write().await;
        if g.len() > threshold {
            g.clear();
        }
    }

    pub async fn invalidate(&self, key: &str) {
        let mut g = self.entries.write().await;
        g.remove(key);
    }

    /// Deduplicate concurrent upstream fetches for identical cache keys (e.g. `getMarketInfoCached`).
    pub async fn get_or_fetch<F, Fut>(&self, key: &str, fetcher: F) -> Result<Value, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Value, String>>,
    {
        if let Some(hit) = self.get(key).await {
            return Ok(hit);
        }

        let (notify, is_leader) = {
            let mut map = self.in_flight.lock().await;
            if let Some(existing) = map.get(key) {
                (Arc::clone(existing), false)
            } else {
                let n = Arc::new(Notify::new());
                map.insert(key.to_string(), Arc::clone(&n));
                (n, true)
            }
        };

        if !is_leader {
            notify.notified().await;
            if let Some(hit) = self.get(key).await {
                return Ok(hit);
            }
            return Err("upstream fetch failed for concurrent caller".to_string());
        }

        let result = fetcher().await;
        if let Ok(ref val) = result {
            self.set(key.to_string(), val.clone()).await;
        }
        {
            let mut map = self.in_flight.lock().await;
            map.remove(key);
        }
        notify.notify_waiters();
        result
    }
}

/// Valkey / Redis connection manager with L1 in-memory cache + graceful offline fallback.
#[derive(Clone)]
pub struct ValkeyCache {
    conn: Option<redis::aio::ConnectionManager>,
    l1: Arc<Mutex<HashMap<String, (Instant, Value)>>>,
}

impl ValkeyCache {
    pub async fn from_env() -> Self {
        let l1 = Arc::new(Mutex::new(HashMap::new()));
        let url = std::env::var("VALKEY_URL")
            .ok()
            .or_else(|| std::env::var("REDIS_URL").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let Some(mut url) = url else {
            info!("[valkey] VALKEY_URL/REDIS_URL not set, running in-memory cache mode");
            return Self { conn: None, l1 };
        };

        let insecure_tls = std::env::var("VALKEY_INSECURE_TLS")
            .or_else(|_| std::env::var("REDIS_INSECURE_TLS"))
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("true");
        if insecure_tls && url.starts_with("rediss://") && !url.ends_with("#insecure") {
            if url.ends_with('/') {
                url.push_str("#insecure");
            } else {
                url.push_str("/#insecure");
            }
        }

        let client = match redis::Client::open(url) {
            Ok(c) => c,
            Err(e) => {
                warn!("[valkey] client init failed (falling back to in-memory): {e}");
                return Self { conn: None, l1 };
            }
        };

        let t0 = std::time::Instant::now();
        let cfg = redis::aio::ConnectionManagerConfig::new()
            .set_number_of_retries(2)
            .set_connection_timeout(Duration::from_secs(3))
            .set_response_timeout(Duration::from_secs(4));

        match tokio::time::timeout(
            Duration::from_secs(10),
            redis::aio::ConnectionManager::new_with_config(client, cfg),
        )
        .await
        {
            Ok(Ok(mgr)) => {
                info!(
                    "[valkey] connected to Valkey/Redis instance in {}ms",
                    t0.elapsed().as_millis()
                );
                Self {
                    conn: Some(mgr),
                    l1,
                }
            }
            Ok(Err(e)) => {
                warn!(
                    "[valkey] connection error after {}ms (falling back to in-memory): {e}",
                    t0.elapsed().as_millis()
                );
                Self { conn: None, l1 }
            }
            Err(_) => {
                warn!("[valkey] connection timed out after 10s (falling back to in-memory)");
                Self { conn: None, l1 }
            }
        }
    }

    pub fn is_configured(&self) -> bool {
        self.conn.is_some()
    }

    pub async fn get_json(&self, key: &str) -> Option<Value> {
        {
            let g = self.l1.lock().expect("l1 mutex poisoned");
            if let Some((at, val)) = g.get(key)
                && at.elapsed() < Duration::from_secs(L1_MEM_TTL_SECS)
            {
                return Some(val.clone());
            }
        }

        let mgr = self.conn.clone()?;
        let mut cmd = redis::cmd("GET");
        cmd.arg(key);
        let raw: Option<String> = Self::query_with_retry(mgr, &cmd).await.ok()?;
        let parsed: Value = serde_json::from_str(&raw?).ok()?;
        self.set_l1(key, parsed.clone());
        Some(parsed)
    }

    pub async fn set_json(&self, key: &str, val: &Value, ttl_secs: u64) {
        self.set_l1(key, val.clone());
        let Some(mgr) = self.conn.clone() else {
            return;
        };
        let Ok(payload) = serde_json::to_string(val) else {
            return;
        };
        let mut cmd = redis::cmd("SET");
        cmd.arg(key).arg(payload);
        if ttl_secs > 0 {
            cmd.arg("EX").arg(ttl_secs);
        }
        if let Err(e) = Self::query_with_retry::<()>(mgr, &cmd).await {
            warn!("[valkey] set_json error for {key}: {e}");
        }
    }

    pub async fn ping_ms(&self) -> Option<u128> {
        let mgr = self.conn.clone()?;
        let t0 = Instant::now();
        let cmd = redis::cmd("PING");
        match Self::query_with_retry::<String>(mgr, &cmd).await {
            Ok(_) => Some(t0.elapsed().as_millis()),
            Err(e) => {
                warn!("[valkey] ping error: {e}");
                None
            }
        }
    }

    async fn query_with_retry<T: redis::FromRedisValue>(
        mut mgr: redis::aio::ConnectionManager,
        cmd: &redis::Cmd,
    ) -> redis::RedisResult<T> {
        match cmd.query_async::<T>(&mut mgr).await {
            Ok(v) => Ok(v),
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(25)).await;
                cmd.query_async::<T>(&mut mgr).await
            }
        }
    }

    fn set_l1(&self, key: &str, val: Value) {
        let mut g = self.l1.lock().expect("l1 mutex poisoned");
        if g.len() >= L1_MEM_CAP
            && !g.contains_key(key)
            && let Some(first) = g.keys().next().cloned()
        {
            g.remove(&first);
        }
        g.insert(key.to_string(), (Instant::now(), val));
    }

    pub async fn del(&self, key: &str) {
        {
            let mut g = self.l1.lock().expect("l1 mutex poisoned");
            g.remove(key);
        }
        let Some(mgr) = self.conn.clone() else {
            return;
        };
        let mut del_cmd = redis::cmd("DEL");
        del_cmd.arg(key);
        if let Err(e) = Self::query_with_retry::<()>(mgr, &del_cmd).await {
            warn!("[valkey] del error for {key}: {e}");
        }
    }

    pub async fn del_prefix(&self, prefix: &str) {
        {
            let mut g = self.l1.lock().expect("l1 mutex poisoned");
            g.retain(|k, _| !k.starts_with(prefix));
        }
        let Some(mgr) = self.conn.clone() else {
            return;
        };
        let mut scan_cmd = redis::cmd("KEYS");
        scan_cmd.arg(format!("{prefix}*"));
        if let Ok(keys) = Self::query_with_retry::<Vec<String>>(mgr.clone(), &scan_cmd).await
            && !keys.is_empty()
        {
            let mut del_cmd = redis::cmd("DEL");
            for k in &keys {
                del_cmd.arg(k);
            }
            if let Err(e) = Self::query_with_retry::<()>(mgr, &del_cmd).await {
                warn!("[valkey] del_prefix error for {prefix}: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn ttl_cache_stores_and_retrieves_entries() {
        let cache = super::TtlCache::new(std::time::Duration::from_secs(5), 4);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        rt.block_on(async {
            cache.set("a".to_string(), json!({"v": 1})).await;
            assert_eq!(cache.get("a").await, Some(json!({"v": 1})));
        });
    }
}
