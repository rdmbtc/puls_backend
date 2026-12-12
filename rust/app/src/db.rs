use std::fmt::Write as _;
use std::str::FromStr;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sqlx::postgres::{
    PgConnectOptions, PgPool, PgPoolOptions, PgRow, PgSslMode, PgValueFormat, PgValueRef,
};
use sqlx::{Column, Row, TypeInfo, ValueRef};
use tracing::{info, warn};

/// Initialize PostgreSQL connection pool from `NEON_DATABASE_URL` or `DATABASE_URL`.
/// Returns `None` gracefully when unset or unreachable so local/offline tests run smoothly.
pub async fn connect_from_env() -> Option<PgPool> {
    let raw_url = std::env::var("NEON_DATABASE_URL")
        .ok()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;

    let mut opts = match PgConnectOptions::from_str(&raw_url) {
        Ok(o) => o,
        Err(e) => {
            warn!("[db] invalid PostgreSQL connection string: {e}");
            return None;
        }
    };

    if let Ok(ca_path) = std::env::var("DATABASE_CA_CERT")
        && !ca_path.trim().is_empty()
    {
        opts = opts
            .ssl_root_cert(ca_path.trim())
            .ssl_mode(PgSslMode::VerifyCa);
    } else if !raw_url.contains("localhost") && !raw_url.contains("127.0.0.1") {
        // Match neon_supabase_adapter.js: encrypted TLS without failing on self-signed Aiven CAs.
        opts = opts.ssl_mode(PgSslMode::Require);
    }

    let max_connections: u32 = std::env::var("PG_POOL_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(35);

    let pool_fut = PgPoolOptions::new()
        .max_connections(max_connections)
        .min_connections(4.min(max_connections))
        .acquire_timeout(Duration::from_secs(8))
        .idle_timeout(Duration::from_secs(300))
        .max_lifetime(Duration::from_secs(1800))
        .connect_with(opts);

    match tokio::time::timeout(Duration::from_secs(8), pool_fut).await {
        Ok(Ok(pool)) => {
            info!("[db] connected sqlx::PgPool (max={max_connections})");
            let idx_pool = pool.clone();
            tokio::spawn(async move {
                ensure_perf_indexes(&idx_pool).await;
            });
            Some(pool)
        }
        Ok(Err(e)) => {
            warn!("[db] connection failed (falling back to in-memory mode): {e}");
            None
        }
        Err(_) => {
            warn!("[db] connection timed out after 6s (falling back to in-memory mode)");
            None
        }
    }
}

/// Convert a single SQLx Postgres row into a JSON object dynamically.
pub fn pg_row_to_json(row: &PgRow) -> Value {
    let mut map = Map::new();
    for (idx, col) in row.columns().iter().enumerate() {
        let name = col.name().to_string();
        let val = decode_column(row, idx, col.type_info().name());
        map.insert(name, val);
    }
    Value::Object(map)
}

fn decode_column(row: &PgRow, idx: usize, type_name: &str) -> Value {
    let raw = match row.try_get_raw(idx) {
        Ok(r) => r,
        Err(_) => return Value::Null,
    };
    if raw.is_null() {
        return Value::Null;
    }

    match type_name {
        "BOOL" => row
            .try_get::<bool, _>(idx)
            .map(Value::Bool)
            .unwrap_or(Value::Null),
        "INT2" => row
            .try_get::<i16, _>(idx)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "INT4" => row
            .try_get::<i32, _>(idx)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "INT8" => row
            .try_get::<i64, _>(idx)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "FLOAT4" => row
            .try_get::<f32, _>(idx)
            .ok()
            .and_then(|f| serde_json::Number::from_f64(f as f64))
            .map(Value::Number)
            .unwrap_or(Value::Null),
        "FLOAT8" => row
            .try_get::<f64, _>(idx)
            .ok()
            .map(crate::express_helpers::v8_num)
            .unwrap_or(Value::Null),
        "NUMERIC" => decode_pg_numeric_raw(&raw)
            .map(crate::express_helpers::v8_num)
            .unwrap_or(Value::Null),
        "JSON" | "JSONB" => row.try_get::<Value, _>(idx).unwrap_or(Value::Null),
        "UUID" => row
            .try_get::<uuid::Uuid, _>(idx)
            .map(|u| Value::String(u.to_string()))
            .unwrap_or(Value::Null),
        "DATE" => row
            .try_get::<chrono::NaiveDate, _>(idx)
            .map(|d| Value::String(d.format("%Y-%m-%d").to_string()))
            .unwrap_or(Value::Null),
        "TIMESTAMPTZ" => row
            .try_get::<chrono::DateTime<chrono::Utc>, _>(idx)
            .map(|dt| Value::String(dt.to_rfc3339()))
            .unwrap_or(Value::Null),
        "TIMESTAMP" => row
            .try_get::<chrono::NaiveDateTime, _>(idx)
            .map(|dt| Value::String(dt.and_utc().to_rfc3339()))
            .unwrap_or(Value::Null),
        "TEXT[]" | "VARCHAR[]" => row
            .try_get::<Vec<String>, _>(idx)
            .map(|v| Value::Array(v.into_iter().map(Value::String).collect()))
            .unwrap_or(Value::Null),
        "INT4[]" => row
            .try_get::<Vec<i32>, _>(idx)
            .map(|v| Value::Array(v.into_iter().map(Value::from).collect()))
            .unwrap_or(Value::Null),
        "INT8[]" => row
            .try_get::<Vec<i64>, _>(idx)
            .map(|v| Value::Array(v.into_iter().map(Value::from).collect()))
            .unwrap_or(Value::Null),
        "FLOAT8[]" => row
            .try_get::<Vec<f64>, _>(idx)
            .map(|v| {
                Value::Array(
                    v.into_iter()
                        .map(crate::express_helpers::v8_num)
                        .collect(),
                )
            })
            .unwrap_or(Value::Null),
        _ => {
            if let Ok(s) = row.try_get::<String, _>(idx) {
                Value::String(s)
            } else if let Ok(v) = row.try_get::<Value, _>(idx) {
                v
            } else {
                json!(null)
            }
        }
    }
}

// Per-query transaction settings: never alter pooled-session or database defaults.
// 16MB lets the complete-trade aggregate hash in memory instead of spilling an
// incremental sort over ~190k heap visits. Bitmap scans remain available for
// market comments, whose visibility map may require a heap fetch for every row.
const AGGREGATE_READ_SETTINGS: &str = "SET LOCAL work_mem = '16MB'; SET LOCAL enable_indexscan = off; SET LOCAL enable_indexonlyscan = off";

pub async fn begin_aggregate_read(pool: &PgPool) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION READ ONLY").execute(&mut *tx).await?;
    for statement in AGGREGATE_READ_SETTINGS.split(';').map(str::trim) {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    Ok(tx)
}

/// Execute an unparameterized SELECT and map all rows to JSON objects.
pub async fn query_all_json(pool: &PgPool, sql: &str) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(sql).fetch_all(pool).await?;
    Ok(rows.iter().map(pg_row_to_json).collect())
}

pub async fn fetch_deployed_markets(pool: &PgPool) -> Result<Vec<Value>, sqlx::Error> {
    query_all_json(pool, "SELECT * FROM deployed_markets").await
}

pub async fn fetch_wallets(pool: &PgPool) -> Result<Vec<Value>, sqlx::Error> {
    query_all_json(pool, "SELECT * FROM wallets").await
}

pub async fn fetch_published_signals(pool: &PgPool) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query("SELECT * FROM creator_signals WHERE status = $1")
        .bind("published")
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(pg_row_to_json).collect())
}

pub async fn fetch_recent_trades(pool: &PgPool, limit: i64) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query("SELECT * FROM trades ORDER BY created_at DESC LIMIT $1")
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(pg_row_to_json).collect())
}

pub async fn fetch_pending_limit_orders(pool: &PgPool) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query("SELECT * FROM limit_orders WHERE status = $1")
        .bind("PENDING")
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(pg_row_to_json).collect())
}

async fn ensure_perf_indexes(pool: &PgPool) {
    let stmts = [
        "CREATE INDEX IF NOT EXISTS idx_trades_state_created_at ON trades (state, created_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_trades_state_user_market ON trades (state, user_id, market_id)",
        "CREATE INDEX IF NOT EXISTS idx_trades_market_state_created ON trades (market_id, state, created_at ASC)",
        "CREATE INDEX IF NOT EXISTS idx_notifications_type_created_at ON notifications (type, created_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_notifications_user_type_created ON notifications (user_id, type, created_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_comments_target_type_id ON comments (target_type, target_id)",
        "CREATE INDEX IF NOT EXISTS idx_x402_payments_created_at ON x402_payments (created_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_creator_signals_status_pub ON creator_signals (status, published_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_blog_posts_status_pub ON blog_posts (status, published_at DESC)",
    ];
    for sql in stmts {
        if let Err(e) = sqlx::query(sql).execute(pool).await {
            warn!("[db] index ensure skipped ({sql}): {e}");
        }
    }
    info!("[db] performance indexes verified");
}

/// Decode a PostgreSQL `NUMERIC` value from either binary (`numeric_send`) or text wire format.
fn decode_pg_numeric_raw(raw: &PgValueRef<'_>) -> Option<f64> {
    match raw.format() {
        PgValueFormat::Text => raw
            .as_str()
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|f| f.is_finite()),
        PgValueFormat::Binary => raw.as_bytes().ok().and_then(decode_pg_numeric_bytes),
    }
}

/// Decode PostgreSQL binary `NUMERIC` wire format (`numeric_send`):
/// header: `ndigits: u16`, `weight: i16`, `sign: u16`, `dscale: u16`,
/// followed by `ndigits` base-10000 `u16` digits.
fn decode_pg_numeric_bytes(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 8 {
        return None;
    }
    let ndigits = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    let weight = i16::from_be_bytes([bytes[2], bytes[3]]) as i32;
    let sign = u16::from_be_bytes([bytes[4], bytes[5]]);
    let neg = match sign {
        0x0000 => false, // NUMERIC_POS
        0x4000 => true,  // NUMERIC_NEG
        _ => return None, // NaN (0xC000), +Inf (0xD000), -Inf (0xF000)
    };
    if ndigits == 0 {
        return Some(0.0);
    }
    if bytes.len() < 8 + ndigits * 2 {
        return None;
    }

    let mut digits = Vec::with_capacity(ndigits);
    for i in 0..ndigits {
        let off = 8 + i * 2;
        let d = u16::from_be_bytes([bytes[off], bytes[off + 1]]);
        if d > 9999 {
            return None;
        }
        digits.push(d);
    }

    let mut s = String::with_capacity(ndigits * 4 + 16);
    if neg {
        s.push('-');
    }

    if weight < 0 {
        s.push('0');
    } else {
        let int_groups = (weight as usize) + 1;
        // 10000^78 > f64::MAX (~1.8e308); reject pathological weights without allocating.
        if int_groups > 80 {
            return None;
        }
        for g in 0..int_groups {
            let d = if g < digits.len() { digits[g] } else { 0 };
            if g == 0 {
                let _ = write!(s, "{d}");
            } else {
                let _ = write!(s, "{d:04}");
            }
        }
    }

    let first_frac_idx = if weight < 0 {
        0usize
    } else {
        (weight as usize) + 1
    };
    if first_frac_idx < digits.len() {
        s.push('.');
        if weight < -1 {
            let zero_groups = ((-weight) - 1) as usize;
            // 10000^-82 < f64::MIN_POSITIVE (~2.2e-308).
            if zero_groups > 85 {
                return Some(0.0);
            }
            for _ in 0..zero_groups {
                s.push_str("0000");
            }
        }
        for &d in &digits[first_frac_idx..] {
            let _ = write!(s, "{d:04}");
        }
    }

    s.parse::<f64>().ok().filter(|f| f.is_finite())
}

#[cfg(test)]
mod tests {
    use super::decode_pg_numeric_bytes;

    /// Opt-in, read-only integration test. Never use connect_from_env here: it
    /// also starts index maintenance. A one-connection pool proves SET LOCAL
    /// does not leak when the same pooled session is reused.
    #[tokio::test]
    #[ignore = "requires AGGREGATE_TEST_DATABASE_URL; read-only live database probe"]
    async fn aggregate_read_settings_are_local_and_preserve_results() {
        use sqlx::postgres::PgPoolOptions;
        let url = std::env::var("AGGREGATE_TEST_DATABASE_URL").unwrap();
        let pool = PgPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
        let baseline: String = sqlx::query_scalar("SHOW work_mem").fetch_one(&pool).await.unwrap();
        let expected: Vec<(i32, i64)> = sqlx::query_as(
            "SELECT k, SUM(v)::bigint FROM (VALUES (1, 2), (1, 3), (2, -1)) t(k,v) GROUP BY k ORDER BY k",
        ).fetch_all(&pool).await.unwrap();
        let mut tx = super::begin_aggregate_read(&pool).await.unwrap();
        let memory: String = sqlx::query_scalar("SHOW work_mem").fetch_one(&mut *tx).await.unwrap();
        assert_eq!(memory, "16MB");
        let readonly: String = sqlx::query_scalar("SHOW transaction_read_only").fetch_one(&mut *tx).await.unwrap();
        assert_eq!(readonly, "on");
        let actual: Vec<(i32, i64)> = sqlx::query_as(
            "SELECT k, SUM(v)::bigint FROM (VALUES (1, 2), (1, 3), (2, -1)) t(k,v) GROUP BY k ORDER BY k",
        ).fetch_all(&mut *tx).await.unwrap();
        assert_eq!(expected, actual);
        tx.commit().await.unwrap();
        let restored: String = sqlx::query_scalar("SHOW work_mem").fetch_one(&pool).await.unwrap();
        assert_eq!(restored, baseline);
        // Rollback/drop is the error/cancellation path used by the callers.
        let tx = super::begin_aggregate_read(&pool).await.unwrap();
        tx.rollback().await.unwrap();
        let restored: String = sqlx::query_scalar("SHOW enable_indexscan").fetch_one(&pool).await.unwrap();
        assert_eq!(restored, "on");
        pool.close().await;
    }

    fn encode_pg_numeric(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + digits.len() * 2);
        out.extend_from_slice(&(digits.len() as u16).to_be_bytes());
        out.extend_from_slice(&weight.to_be_bytes());
        out.extend_from_slice(&sign.to_be_bytes());
        out.extend_from_slice(&dscale.to_be_bytes());
        for &d in digits {
            out.extend_from_slice(&d.to_be_bytes());
        }
        out
    }

    #[test]
    fn decodes_zero_and_fractional_trade_amounts() {
        assert_eq!(decode_pg_numeric_bytes(&encode_pg_numeric(0, 0x0000, 0, &[])), Some(0.0));
        assert_eq!(decode_pg_numeric_bytes(&encode_pg_numeric(-1, 0x0000, 2, &[3500])), Some(0.35));
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(-2, 0x0000, 6, &[100])),
            Some(0.000001)
        );
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(0, 0x0000, 1, &[2, 5000])),
            Some(2.5)
        );
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(0, 0x0000, 6, &[1, 9253, 4300])),
            Some(1.925343)
        );
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(-1, 0x0000, 5, &[3435, 1000])),
            Some(0.34351)
        );
    }

    #[test]
    fn decodes_integers_negatives_and_trailing_zero_groups() {
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(1, 0x0000, 0, &[1])),
            Some(10000.0)
        );
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(1, 0x4000, 4, &[1, 2345, 6789])),
            Some(-12345.6789)
        );
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(0, 0x0000, 0, &[1])),
            Some(1.0)
        );
    }

    #[test]
    fn rejects_special_and_malformed_values() {
        assert_eq!(decode_pg_numeric_bytes(&encode_pg_numeric(0, 0xC000, 0, &[])), None); // NaN
        assert_eq!(decode_pg_numeric_bytes(&encode_pg_numeric(0, 0xD000, 0, &[])), None); // +Inf
        assert_eq!(decode_pg_numeric_bytes(&encode_pg_numeric(0, 0xF000, 0, &[])), None); // -Inf
        assert_eq!(decode_pg_numeric_bytes(&[0, 1, 0]), None); // truncated header
        assert_eq!(decode_pg_numeric_bytes(&encode_pg_numeric(0, 0x0000, 0, &[10000])), None); // digit > 9999
        assert_eq!(decode_pg_numeric_bytes(&encode_pg_numeric(200, 0x0000, 0, &[1])), None); // overflow guard
        assert_eq!(
            decode_pg_numeric_bytes(&encode_pg_numeric(-200, 0x0000, 800, &[1])),
            Some(0.0)
        ); // underflow guard
    }
}
