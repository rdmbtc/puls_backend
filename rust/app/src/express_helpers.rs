use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Extension;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::AppState;

/// Request ID attached to request extensions and `x-request-id` response header.
#[derive(Clone, Debug)]
pub struct RequestId(pub String);

/// Format an `f64` as integer JSON when whole (matching V8 `JSON.stringify` behavior).
pub fn v8_num(v: f64) -> Value {
    if !v.is_finite() {
        return Value::Null;
    }
    if v.fract() == 0.0 && v >= (i64::MIN as f64) && v <= (i64::MAX as f64) {
        return Value::from(v as i64);
    }
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

pub(crate) fn compute_etag(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("W/\"{x:x}-{h:x}\"", x = bytes.len(), h = hasher.finish())
}

fn attach_common_headers_with_etag(headers: &mut HeaderMap, etag: &str) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(
            "PAYMENT-REQUIRED, ratelimit-limit, ratelimit-remaining, ratelimit-reset, ETag",
        ),
    );
    if let Ok(ev) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, ev);
    }
}

fn attach_common_headers(headers: &mut HeaderMap, etag_bytes: &[u8]) {
    let etag = compute_etag(etag_bytes);
    attach_common_headers_with_etag(headers, &etag);
}

/// Zero-copy JSON response using pre-serialized UTF-8 bytes and pre-computed ETag from L1 cache.
pub fn json_response_wire(status: StatusCode, wire: &crate::cache::PreSerializedJson) -> Response {
    let mut resp = Response::new(Body::from(wire.bytes.clone()));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    attach_common_headers_with_etag(h, &wire.etag);
    resp
}

pub fn json_response(status: StatusCode, body: &Value) -> Response {
    let json_text = serde_json::to_string(body)
        .unwrap_or_else(|_| "{}".to_string())
        .replace(":1e-6", ":0.000001");

    let mut resp = Response::new(Body::from(json_text.clone()));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    attach_common_headers(h, json_text.as_bytes());
    resp
}

pub fn json_response_with_cache(status: StatusCode, body: &Value, cache_control: &str) -> Response {
    let mut resp = json_response(status, body);
    if let Ok(cc) = HeaderValue::from_str(cache_control) {
        resp.headers_mut().insert(header::CACHE_CONTROL, cc);
    }
    resp
}

pub fn text_response(
    status: StatusCode,
    body: &str,
    content_type: &'static str,
    cache_control: Option<&str>,
) -> Response {
    let mut resp = Response::new(Body::from(body.to_string()));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(cc) = cache_control
        && let Ok(hv) = HeaderValue::from_str(cc)
    {
        h.insert(header::CACHE_CONTROL, hv);
    }
    attach_common_headers(h, body.as_bytes());
    resp
}

struct CacheRule {
    re: Regex,
    ttl_secs: u64,
}

fn public_cache_rules() -> &'static [CacheRule] {
    static RULES: OnceLock<Vec<CacheRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let specs: [(&str, u64); 29] = [
            (r"^/sitemap\.xml$", 60),
            (
                r"^/api/(blog|swap|tips|comments|support|referrals)/config/?$",
                300,
            ),
            (r"^/api/x402/info/?$", 300),
            (r"^/api/x402/payments/?$", 10),
            (r"^/api/og/market/", 300),
            (r"^/api/markets/?$", 15),
            (
                r"^/api/market/(info|resolution-status|price-history)/?$",
                20,
            ),
            (r"^/api/market/insight/?$", 30),
            (r"^/api/trade/recent/?$", 5),
            (r"^/api/stats/?$", 10),
            (r"^/api/live/?$", 5),
            (r"^/api/economy/feed/?$", 15),
            (r"^/api/agents/(roster|feed|bonds|house|pnl|duels|reputation)/?$", 15),
            (r"^/api/agents/bonds/report/?$", 30),
            (r"^/api/invest/agents/?$", 20),
            (r"^/api/walrus/memory-eval/stats/?$", 15),
            (r"^/api/streams/(config|live|history|stats/summary)/?$", 15),
            (r"^/api/signals/?$", 15),
            (r"^/api/proofs/(recent|[0-9]+)/?$", 15),
            (r"^/api/oracle/", 15),
            (r"^/api/alpha/list/?$", 20),
            (r"^/api/(points|referrals)/leaderboard/?$", 30),
            (r"^/api/leaderboard/?$", 30),
            (r"^/api/profile/[^/]+/?$", 30),
            (r"^/api/blog/?$", 30),
            (r"^/api/blog/[^/]+/?$", 30),
            (r"^/api/gateway/chains/?$", 300),
            (r"^/api/lepton/info/?$", 300),
            (r"^/api/walrus/blob/", 86400),
        ];
        specs
            .into_iter()
            .filter_map(|(pat, ttl)| {
                Regex::new(pat)
                    .ok()
                    .map(|re| CacheRule { re, ttl_secs: ttl })
            })
            .collect()
    })
}

pub fn default_get_cache_control(path: &str) -> String {
    for rule in public_cache_rules() {
        if rule.re.is_match(path) {
            let s = rule.ttl_secs;
            return format!(
                "public, max-age={s}, s-maxage={s}, stale-while-revalidate={}",
                s * 3
            );
        }
    }
    "no-store".to_string()
}

pub fn extract_client_key(headers: &HeaderMap, peer_ip: Option<String>) -> String {
    if let Some(cf) = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return cf.to_string();
    }
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return xff.to_string();
    }
    peer_ip.unwrap_or_else(|| "127.0.0.1".to_string())
}

fn is_allowed_origin(origin: &str) -> bool {
    let raw = std::env::var("ALLOWED_ORIGINS").unwrap_or_default();
    let allowed: Vec<&str> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if allowed.is_empty() {
        return true;
    }
    if allowed.contains(&origin) {
        return true;
    }
    let lower = origin.to_ascii_lowercase();
    lower.ends_with(".pulsmarket.tech")
        || lower.ends_with("pulsmarket.tech")
        || lower.contains("localhost")
        || lower.contains("127.0.0.1")
}

/// Global Express-equivalent middleware (`generalLimiter`, `x-request-id`, `Cache-Control`, timeout, CORS).
/// Leaves `/api/health` exempt from `generalLimiter` and `x-request-id` to match `server.js` mount order.
pub async fn express_global_middleware(
    Extension(state): Extension<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let is_api_health = path == "/api/health";

    let if_none_match = if method == Method::GET {
        req.headers()
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };

    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let req_allow_headers = req
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if let Some(ref orig) = origin
        && !is_allowed_origin(orig)
    {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": "CORS not allowed" }),
        );
    }

    // Handle preflight CORS cleanly matching `cors()` middleware.
    if method == Method::OPTIONS {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NO_CONTENT;
        apply_cors_headers(
            resp.headers_mut(),
            origin.as_deref(),
            &path,
            req_allow_headers.as_deref(),
            true,
        );
        return resp;
    }

    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip().to_string());
    let client_key = extract_client_key(req.headers(), peer_ip);

    let mut rate_decision = None;
    let mut req_id = None;

    if !is_api_health {
        let decision = state.limiters.general.check(&client_key);
        if !decision.allowed {
            let mut resp = json_response_with_cache(
                StatusCode::TOO_MANY_REQUESTS,
                &json!({ "error": decision.message_error }),
                "no-store",
            );
            apply_cors_headers(
                resp.headers_mut(),
                origin.as_deref(),
                &path,
                req_allow_headers.as_deref(),
                false,
            );
            apply_rate_limit_headers(resp.headers_mut(), &decision);
            return resp;
        }
        rate_decision = Some(decision);

        let id = req
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        req.extensions_mut().insert(RequestId(id.clone()));
        req_id = Some(id);
    }

    let is_streaming = matches!(
        path.as_str(),
        "/api/trade/stream" | "/stream" | "/api/stream"
    ) || req
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("text/event-stream"))
        || path.starts_with("/socket.io");

    let no_compress = is_streaming
        || matches!(
            path.as_str(),
            "/api/copilot/chat" | "/api/agent/chat" | "/api/oracle/ask"
        );
    if no_compress {
        req.headers_mut().remove(header::ACCEPT_ENCODING);
    }

    let mut resp = if is_streaming {
        next.run(req).await
    } else {
        let timeout_ms = if path.starts_with("/api/demo")
            || path.starts_with("/api/walrus/memory-eval/run")
            || path.starts_with("/api/agents/walrus-purchase")
            || path.ends_with("/walrus-buy")
            || path.starts_with("/api/auth/google/exchange")
            || (path.starts_with("/api/signals/") && path.ends_with("/unlock"))
            || path.starts_with("/api/x402/signals/")
        {
            95_000
        } else if path.starts_with("/api/trade")
            || path.starts_with("/api/agent/chat")
            || path.starts_with("/api/rpc-proxy")
            || path.starts_with("/api/x402/research")
        {
            60_000
        } else {
            30_000
        };
        match tokio::time::timeout(Duration::from_millis(timeout_ms), next.run(req)).await {
            Ok(r) => r,
            Err(_) => json_response(
                StatusCode::GATEWAY_TIMEOUT,
                &json!({
                    "error": "Gateway timeout",
                    "path": path,
                    "method": method.as_str(),
                }),
            ),
        }
    };

    if method == Method::GET
        && resp.status() == StatusCode::OK
        && let Some(ref inm) = if_none_match
        && let Some(etag) = resp.headers().get(header::ETAG).and_then(|v| v.to_str().ok())
    {
        let matched = inm == "*"
            || inm
                .split(',')
                .any(|tag| tag.trim().trim_start_matches("W/") == etag.trim_start_matches("W/"));
        if matched {
            *resp.status_mut() = StatusCode::NOT_MODIFIED;
            *resp.body_mut() = Body::empty();
            resp.headers_mut().remove(header::CONTENT_LENGTH);
            resp.headers_mut().remove(header::CONTENT_TYPE);
        }
    }

    let h = resp.headers_mut();
    apply_cors_headers(
        h,
        origin.as_deref(),
        &path,
        req_allow_headers.as_deref(),
        false,
    );

    if method == Method::GET && !h.contains_key(header::CACHE_CONTROL) {
        let cc = default_get_cache_control(&path);
        if let Ok(hv) = HeaderValue::from_str(&cc) {
            h.insert(header::CACHE_CONTROL, hv);
        }
    }

    if let Some(decision) = rate_decision
        && resp.extensions().get::<RouteRateLimited>().is_none()
    {
        apply_rate_limit_headers(resp.headers_mut(), &decision);
    }
    let h = resp.headers_mut();
    if let Some(id) = req_id
        && let Ok(hv) = HeaderValue::from_str(&id)
    {
        h.insert("x-request-id", hv);
    }

    resp
}

pub fn apply_rate_limit_headers(headers: &mut HeaderMap, d: &crate::state::RateLimitDecision) {
    if let Ok(hv) = HeaderValue::from_str(&d.limit.to_string()) {
        headers.insert("ratelimit-limit", hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&format!("{};w={}", d.limit, d.window_secs)) {
        headers.insert("ratelimit-policy", hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&d.remaining.to_string()) {
        headers.insert("ratelimit-remaining", hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&d.reset_secs.to_string()) {
        headers.insert("ratelimit-reset", hv);
    }
}

fn apply_cors_headers(
    headers: &mut HeaderMap,
    origin: Option<&str>,
    path: &str,
    req_allow_headers: Option<&str>,
    is_preflight: bool,
) {
    if let Some(orig) = origin
        && !orig.is_empty()
        && let Ok(hv) = HeaderValue::from_str(orig)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
    );
    let allow_headers_val = req_allow_headers
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.is_ascii())
        .and_then(|s| HeaderValue::from_str(s).ok())
        .unwrap_or_else(|| {
            HeaderValue::from_static(
                "Content-Type, Authorization, X-Requested-With, payment-signature, PAYMENT-SIGNATURE, x-api-key, x-qn-secret, Accept, Origin",
            )
        });
    headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, allow_headers_val);
    if is_preflight {
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("86400"),
        );
    }
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(
            "PAYMENT-REQUIRED, ratelimit-limit, ratelimit-remaining, ratelimit-reset",
        ),
    );
    if headers.get(header::VARY).and_then(|v| v.to_str().ok())
        != Some("Origin, Accept, Accept-Encoding")
    {
        let vary = if matches!(
            path,
            "/api/copilot/chat" | "/api/agent/chat" | "/api/oracle/ask"
        ) {
            "Origin"
        } else {
            "Origin, Accept-Encoding"
        };
        headers.insert(header::VARY, HeaderValue::from_static(vary));
    }
}

pub fn express_redirect_307(target: &str) -> Response {
    let body_text = format!("Temporary Redirect. Redirecting to {target}");
    let mut resp = Response::new(Body::from(body_text));
    *resp.status_mut() = StatusCode::TEMPORARY_REDIRECT;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Ok(loc) = HeaderValue::from_str(target) {
        h.insert(header::LOCATION, loc);
    }
    h.insert(
        header::VARY,
        HeaderValue::from_static("Origin, Accept, Accept-Encoding"),
    );
    resp
}

pub async fn json_404(req: Request) -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({
            "error": "Not found",
            "path": req.uri().path(),
            "method": req.method().as_str(),
        }),
    )
}

#[derive(Clone, Copy)]
pub struct RouteRateLimited;

pub fn attach_route_limiter_headers(resp: &mut Response, d: &crate::state::RateLimitDecision) {
    apply_rate_limit_headers(resp.headers_mut(), d);
    resp.extensions_mut().insert(RouteRateLimited);
}

/// Apply route-specific rate limiter (rpc, strict, trade, activate) and return its decision for headers.
pub fn take_route_limiter(
    limiter: &crate::state::FixedRateLimiter,
    headers: &HeaderMap,
) -> Result<crate::state::RateLimitDecision, Response> {
    let key = extract_client_key(headers, None);
    let decision = limiter.check(&key);
    if decision.allowed {
        return Ok(decision);
    }
    let mut resp = json_response_with_cache(
        StatusCode::TOO_MANY_REQUESTS,
        &json!({ "error": decision.message_error }),
        "no-store",
    );
    apply_rate_limit_headers(resp.headers_mut(), &decision);
    Err(resp)
}

/// Apply strict / trade / activate per-route rate limiters matching Express route middlewares.
#[allow(dead_code)]
pub fn check_route_limiter(
    limiter: &crate::state::FixedRateLimiter,
    headers: &HeaderMap,
) -> Option<Response> {
    take_route_limiter(limiter, headers).err()
}
