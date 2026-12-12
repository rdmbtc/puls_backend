//! Внешние источники данных для агентов: поиск, новости, отзывы, Reddit, APK.
//!
//! Все эндпоинты отдают нормализованный JSON вида
//! `{"ok":true,"source":"freeserp","query":"...","items":[...]}` либо
//! `{"ok":false,"error":"..."}`. Ключи читаются из окружения, так что
//! незаполненные интеграции просто отвечают `not_configured`.

use std::env;
use std::time::Duration;

use axum::extract::{Extension, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::state::AppState;

const FREESERP: &str = "https://freeserp.ai/api.php";
const FREENEWS: &str = "https://freenewsapi.ai/v1/search";
const TRUSTBURN_SEARCH: &str = "https://api.trustburn.com/search";
const TRUSTBURN_COMPANY: &str = "https://api.trustburn.com/company";
const REDDITAPP: &str = "https://api.redditapp.com/v1/search";
const APKAPI: &str = "https://apkapi.com/api/v1/app";

fn env_val(name: &str) -> String {
    env::var(name).unwrap_or_default().trim().to_string()
}

fn fail(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

fn ok(source: &str, query: &str, items: Value, extra: Value) -> Response {
    let mut body = json!({
        "ok": true,
        "source": source,
        "query": query,
        "count": items.as_array().map(|a| a.len()).unwrap_or(0),
        "items": items,
    });
    if let (Some(obj), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    (StatusCode::OK, Json(body)).into_response()
}

async fn get_json(http: &crate::reqwest::Client, url: &str, headers: Vec<(&str, String)>) -> Result<(StatusCode, Value), String> {
    let mut req = http.get(url).timeout(Duration::from_secs(25));
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(|e| format!("network: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("body: {e}"))?;
    let value: Value = serde_json::from_str(&text)
        .unwrap_or_else(|_| json!({"raw": text.chars().take(2000).collect::<String>()}));
    Ok((status, value))
}

// ---------- /api/tools/search ----------

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: Option<String>,
    pub index: Option<String>,
    pub size: Option<u32>,
    pub lang: Option<String>,
    pub fresh: Option<String>,
    pub from: Option<u32>,
}

/// Поиск по вебу и каталогу сайтов (FreeSerp, без ключа).
pub async fn tools_search(Extension(state): Extension<Arc<AppState>>, Query(p): Query<SearchQuery>) -> Response {
    let q = match p.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => q.to_string(),
        None => return fail(StatusCode::BAD_REQUEST, "missing q"),
    };
    let index = match p.index.as_deref().unwrap_or("multi") {
        i @ ("web" | "global" | "sites" | "main" | "multi" | "all") => i.to_string(),
        other => return fail(StatusCode::BAD_REQUEST, format!("bad index: {other}")),
    };
    let size = p.size.unwrap_or(10).clamp(1, 100);

    let mut url = format!(
        "{FREESERP}?index={}&q={}&size={}",
        urlencode(&index),
        urlencode(&q),
        size
    );
    if let Some(lang) = p.lang.as_deref().filter(|s| !s.is_empty()) {
        url.push_str(&format!("&lang={}", urlencode(lang)));
    }
    if p.fresh.as_deref() == Some("1") {
        url.push_str("&fresh=1");
    }
    if let Some(from) = p.from {
        url.push_str(&format!("&from={from}"));
    }

    match get_json(&state.http, &url, vec![("User-Agent", "puls-backend/1.0".into())]).await {
        Ok((status, body)) => {
            if !status.is_success() {
                return (status, Json(body)).into_response();
            }
            let items = body.get("results").cloned().unwrap_or_else(|| json!([]));
            ok("freeserp", &q, items, json!({"index": index, "took_ms": body.get("took_ms")}))
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

// ---------- /api/tools/news ----------

#[derive(Debug, Deserialize)]
pub struct NewsQuery {
    pub q: Option<String>,
    pub size: Option<u32>,
    pub country: Option<String>,
    pub lang: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// Новостной поток (FreeNewsAPI). Нужен FREENEWS_API_KEY.
pub async fn tools_news(Extension(state): Extension<Arc<AppState>>, Query(p): Query<NewsQuery>) -> Response {
    let key = env_val("FREENEWS_API_KEY");
    if key.is_empty() {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "not_configured: FREENEWS_API_KEY");
    }
    let q = match p.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => q.to_string(),
        None => return fail(StatusCode::BAD_REQUEST, "missing q"),
    };
    let mut url = format!("{FREENEWS}?q={}&size={}", urlencode(&q), p.size.unwrap_or(10).clamp(1, 100));
    for (name, value) in [("country", &p.country), ("lang", &p.lang), ("from", &p.from), ("to", &p.to)] {
        if let Some(v) = value.as_deref().filter(|s| !s.is_empty()) {
            url.push_str(&format!("&{name}={}", urlencode(v)));
        }
    }

    match get_json(&state.http, &url, vec![("X-API-Key", key), ("User-Agent", "puls-backend/1.0".into())]).await {
        Ok((status, body)) => {
            if !status.is_success() {
                return (status, Json(body)).into_response();
            }
            let items = body
                .get("articles")
                .or_else(|| body.get("results"))
                .or_else(|| body.get("data"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            ok("freenewsapi", &q, items, json!({}))
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

// ---------- /api/tools/reviews ----------

#[derive(Debug, Deserialize)]
pub struct ReviewsQuery {
    pub q: Option<String>,
    pub domain: Option<String>,
}

/// Отзывы о компаниях (Trustburn, без ключа).
pub async fn tools_reviews(Extension(state): Extension<Arc<AppState>>, Query(p): Query<ReviewsQuery>) -> Response {
    let (url, label) = if let Some(domain) = p.domain.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        (format!("{TRUSTBURN_COMPANY}?domain={}", urlencode(domain)), domain.to_string())
    } else if let Some(q) = p.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        (format!("{TRUSTBURN_SEARCH}?q={}", urlencode(q)), q.to_string())
    } else {
        return fail(StatusCode::BAD_REQUEST, "need q or domain");
    };

    match get_json(&state.http, &url, vec![("User-Agent", "puls-backend/1.0".into())]).await {
        Ok((status, body)) => {
            if !status.is_success() {
                return (status, Json(body)).into_response();
            }
            let items = body
                .get("results")
                .cloned()
                .or_else(|| body.get("company").cloned())
                .unwrap_or_else(|| json!([]));
            ok("trustburn", &label, items, json!({"count": body.get("count")}))
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

// ---------- /api/tools/reddit ----------

#[derive(Debug, Deserialize)]
pub struct RedditQuery {
    pub q: Option<String>,
    pub subreddit: Option<String>,
    pub limit: Option<u32>,
    pub page: Option<u32>,
}

/// Архив Reddit (RedditApp API). Нужен REDDITAPP_API_KEY (платный, $1/1000).
pub async fn tools_reddit(Extension(state): Extension<Arc<AppState>>, Query(p): Query<RedditQuery>) -> Response {
    let key = env_val("REDDITAPP_API_KEY");
    if key.is_empty() {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "not_configured: REDDITAPP_API_KEY");
    }
    let q = match p.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => q.to_string(),
        None => return fail(StatusCode::BAD_REQUEST, "missing q"),
    };
    let mut url = format!(
        "{REDDITAPP}?q={}&limit={}&page={}",
        urlencode(&q),
        p.limit.unwrap_or(25).clamp(1, 100),
        p.page.unwrap_or(1).clamp(1, 100)
    );
    if let Some(sub) = p.subreddit.as_deref().filter(|s| !s.is_empty()) {
        url.push_str(&format!("&subreddit={}", urlencode(sub)));
    }

    match get_json(&state.http, &url, vec![("X-API-Key", key), ("User-Agent", "puls-backend/1.0".into())]).await {
        Ok((status, body)) => {
            if !status.is_success() {
                return (status, Json(body)).into_response();
            }
            let items = body
                .get("results")
                .or_else(|| body.get("data"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            ok("redditapp", &q, items, json!({"total": body.get("total")}))
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

// ---------- /api/tools/apk ----------

#[derive(Debug, Deserialize)]
pub struct ApkQuery {
    pub id: Option<String>,
}

/// Данные Android-приложения из Google Play (APK API). Нужен APKAPI_KEY.
pub async fn tools_apk(Extension(state): Extension<Arc<AppState>>, Query(p): Query<ApkQuery>) -> Response {
    let key = env_val("APKAPI_KEY");
    if key.is_empty() {
        return fail(StatusCode::SERVICE_UNAVAILABLE, "not_configured: APKAPI_KEY");
    }
    let id = match p.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => return fail(StatusCode::BAD_REQUEST, "missing id"),
    };
    let url = format!("{APKAPI}?id={}", urlencode(&id));

    match get_json(&state.http, &url, vec![("X-API-Key", key), ("User-Agent", "puls-backend/1.0".into())]).await {
        Ok((status, body)) => {
            if !status.is_success() {
                return (status, Json(body)).into_response();
            }
            let app = body.get("app").cloned().unwrap_or(Value::Null);
            ok("apkapi", &id, json!([app]), json!({"tokens": body.get("_tokens")}))
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

// ---------- /api/tools/status ----------

/// Какие интеграции настроены. Без ключей — только freeserp и trustburn.
pub async fn tools_status() -> Response {
    let reddit = !env_val("REDDITAPP_API_KEY").is_empty();
    let news = !env_val("FREENEWS_API_KEY").is_empty();
    let apk = !env_val("APKAPI_KEY").is_empty();
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "tools": {
                "search": {"ready": true, "provider": "freeserp", "needs_key": false,
                            "params": ["q", "index=web|sites|multi", "size", "lang", "fresh"]},
                "reviews": {"ready": true, "provider": "trustburn", "needs_key": false,
                             "params": ["q", "domain"]},
                "news": {"ready": news, "provider": "freenewsapi", "needs_key": true,
                          "env": "FREENEWS_API_KEY", "params": ["q", "size", "country", "lang", "from", "to"]},
                "reddit": {"ready": reddit, "provider": "redditapp", "needs_key": true,
                            "env": "REDDITAPP_API_KEY", "params": ["q", "subreddit", "limit", "page"]},
                "apk": {"ready": apk, "provider": "apkapi", "needs_key": true,
                         "env": "APKAPI_KEY", "params": ["id"]}
            }
        })),
    )
        .into_response()
}

fn urlencode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 3);
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*byte as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/api/tools/search", get(tools_search))
        .route("/api/tools/news", get(tools_news))
        .route("/api/tools/reviews", get(tools_reviews))
        .route("/api/tools/reddit", get(tools_reddit))
        .route("/api/tools/apk", get(tools_apk))
        .route("/api/tools/status", get(tools_status))
}
