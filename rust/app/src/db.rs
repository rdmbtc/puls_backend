use std::str::FromStr;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgRow, PgSslMode};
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
        .unwrap_or(20);

    let pool_fut = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(10))
        .connect_with(opts);

    match tokio::time::timeout(Duration::from_secs(6), pool_fut).await {
        Ok(Ok(pool)) => {
            info!("[db] connected sqlx::PgPool (max={max_connections})");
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
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        "JSON" | "JSONB" => row.try_get::<Value, _>(idx).unwrap_or(Value::Null),
        "UUID" => row
            .try_get::<uuid::Uuid, _>(idx)
            .map(|u| Value::String(u.to_string()))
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
