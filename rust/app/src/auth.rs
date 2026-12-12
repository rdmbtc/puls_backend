use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode};
use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, JwkSet};
use jsonwebtoken::{
    Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, decode_header, encode,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::state::{AppState, JwksCacheEntry};

const KEY_PREFIX: &str = "pk_live_";
const JWKS_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct AuthenticatedUser {
    pub user_id: String,
    pub raw_id: String,
    pub is_web3_guest: bool,
    pub email: Option<String>,
    pub claims: Value,
}

/// Port of `pulsSessionSecret()` in `lib/auth_verify.js`.
/// Derives signing secret from `PULS_SESSION_SECRET`, or deterministic HMAC-less SHA-256 of
/// `CIRCLE_ENTITY_SECRET` / `SUPABASE_SERVICE_ROLE_KEY`, or ephemeral process secret.
pub fn puls_session_secret() -> String {
    if let Ok(s) = std::env::var("PULS_SESSION_SECRET")
        && !s.trim().is_empty()
    {
        return s.trim().to_string();
    }
    static EPHEMERAL: OnceLock<String> = OnceLock::new();
    if let Ok(s) = std::env::var("CIRCLE_ENTITY_SECRET")
        && !s.trim().is_empty()
    {
        return sha256_hex(format!("puls-session:circle:{}", s.trim()).as_bytes());
    }
    if let Ok(s) = std::env::var("SUPABASE_SERVICE_ROLE_KEY")
        && !s.trim().is_empty()
    {
        return sha256_hex(format!("puls-session:supa:{}", s.trim()).as_bytes());
    }
    EPHEMERAL
        .get_or_init(|| format!("puls-ephemeral-{}", uuid::Uuid::new_v4()))
        .clone()
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Sign a 30-day HS256 Puls Direct JWT.
///
/// `iat` is always restamped and an already-past `exp` is always replaced: a
/// re-signed payload must never inherit the expiry of the token it came from,
/// otherwise `/api/auth/refresh` hands the client a token that is expired on
/// arrival and the browser loops on 401 forever.
pub fn sign_puls_direct_token(payload: &Value) -> Result<String, String> {
    let secret = puls_session_secret();
    let issued_at = now_secs();

    let mut obj = payload.as_object().cloned().unwrap_or_default();
    obj.insert("iat".to_string(), Value::from(issued_at));
    let exp_is_future = obj
        .get("exp")
        .and_then(Value::as_u64)
        .map(|exp| exp > issued_at)
        .unwrap_or(false);
    if !exp_is_future {
        obj.insert("exp".to_string(), Value::from(issued_at + 30 * 24 * 3600));
    }

    encode(
        &Header::new(Algorithm::HS256),
        &Value::Object(obj),
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| e.to_string())
}

/// Re-issue a verified payload with a brand-new validity window.
/// Used by `/api/auth/refresh` so a returning user gets a genuinely fresh
/// token instead of a re-signed copy of the expired claims.
pub fn freshen_direct_payload(payload: &Value, ttl_secs: u64) -> Value {
    let issued_at = now_secs();
    let mut obj = payload.as_object().cloned().unwrap_or_default();
    obj.insert("iat".to_string(), Value::from(issued_at));
    obj.insert(
        "exp".to_string(),
        Value::from(issued_at.saturating_add(ttl_secs.max(60))),
    );
    Value::Object(obj)
}

/// Strictly verify a Puls Direct HS256 JWT. Rejects unsigned, forged, legacy, or expired tokens.
pub fn verify_puls_direct_token(token: &str) -> Option<Value> {
    verify_puls_direct_token_with_grace(token, 0)
}

/// Verify a Puls Direct HS256 JWT, optionally allowing tokens expired up to `max_expired_secs` ago
/// (strictly used by `/api/auth/refresh` so returning users seamlessly renew without 401 loops).
pub fn verify_puls_direct_token_with_grace(token: &str, max_expired_secs: u64) -> Option<Value> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let header = decode_header(token).ok()?;
    if header.alg != Algorithm::HS256 {
        return None;
    }

    let secret = puls_session_secret();
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    validation.validate_exp = max_expired_secs == 0;
    validation.required_spec_claims.clear();

    let data = decode::<Value>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .ok()?;
    if max_expired_secs > 0 {
        let exp = data.claims.get("exp").and_then(Value::as_u64)?;
        let now = now_secs();
        if now > exp.saturating_add(max_expired_secs) {
            return None;
        }
    }
    Some(data.claims)
}

/// Verify a Supabase JWT using cached JWKS (10-minute TTL). Supports ES256 and RS256.
pub async fn verify_supabase_jwt(
    state: &AppState,
    token: &str,
    supabase_url: &str,
) -> Option<Value> {
    let token = token.trim();
    let base = supabase_url.trim().trim_end_matches('/');
    if token.is_empty() || base.is_empty() {
        return None;
    }

    let header = decode_header(token).ok()?;
    let alg = match header.alg {
        Algorithm::ES256 | Algorithm::RS256 => header.alg,
        _ => return None, // reject alg:none, HS256 confusion, etc.
    };

    let keys = get_jwks_keys(state, base).await?;
    let key_val = if let Some(ref kid) = header.kid {
        keys.iter()
            .find(|k| k.get("kid").and_then(Value::as_str) == Some(kid.as_str()))?
            .clone()
    } else {
        keys.first()?.clone()
    };

    let jwk: Jwk = serde_json::from_value(key_val).ok()?;
    let decoding_key = match &jwk.algorithm {
        AlgorithmParameters::EllipticCurve(_) | AlgorithmParameters::RSA(_) => {
            DecodingKey::from_jwk(&jwk).ok()?
        }
        _ => return None,
    };

    let mut validation = Validation::new(alg);
    validation.leeway = 0;
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.required_spec_claims.clear();

    let claims = decode::<Value>(token, &decoding_key, &validation)
        .ok()?
        .claims;

    let sub = claims.get("sub").and_then(Value::as_str)?;
    if sub.is_empty() {
        return None;
    }
    if let Some(iss) = claims.get("iss").and_then(Value::as_str)
        && iss != format!("{base}/auth/v1")
    {
        return None;
    }

    Some(claims)
}

async fn get_jwks_keys(state: &AppState, base: &str) -> Option<Vec<Value>> {
    {
        let g = state.jwks_cache.read().expect("jwks rwlock poisoned");
        if let Some(entry) = g.as_ref()
            && entry.fetched_at.elapsed() < JWKS_TTL
            && !entry.keys.is_empty()
        {
            return Some(entry.keys.clone());
        }
    }

    let url = format!("{base}/auth/v1/.well-known/jwks.json");
    let resp = tokio::time::timeout(Duration::from_secs(5), state.http.get(&url).send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let jwks: JwkSet = resp.json().await.ok()?;
    let values: Vec<Value> = jwks
        .keys
        .into_iter()
        .filter_map(|k| serde_json::to_value(k).ok())
        .collect();
    if values.is_empty() {
        return None;
    }

    let mut g = state.jwks_cache.write().expect("jwks rwlock poisoned");
    *g = Some(JwksCacheEntry {
        fetched_at: Instant::now(),
        keys: values.clone(),
    });
    Some(values)
}

pub fn normalize_supabase_uid(sub: &str) -> String {
    if sub.starts_with("supabase_") {
        sub.to_string()
    } else {
        format!("supabase_{sub}")
    }
}

pub fn is_web3_guest_id(raw: &str) -> bool {
    raw.starts_with("0x") || raw.starts_with("eth_0x")
}

/// Port of `authenticateUser` in `server.js` (401 on missing/invalid token; supports web3 guest bypass).
pub async fn authenticate_user(
    state: &AppState,
    headers: &HeaderMap,
    query_user_id: Option<&str>,
    body_user_id: Option<&str>,
    query_auth_token: Option<&str>,
    body_auth_token: Option<&str>,
) -> Result<AuthenticatedUser, (StatusCode, Value)> {
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| s.to_ascii_lowercase().starts_with("bearer "))
        .map(|s| s[7..].trim().to_string());

    let token = bearer
        .or_else(|| {
            query_auth_token
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            body_auth_token
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    let candidate_uid = body_user_id
        .or(query_user_id)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if token.is_none()
        && let Some(uid) = candidate_uid
        && is_web3_guest_id(uid)
    {
        return Ok(AuthenticatedUser {
            user_id: uid.to_string(),
            raw_id: uid.to_string(),
            is_web3_guest: true,
            email: None,
            claims: json!({ "sub": uid, "web3Guest": true }),
        });
    }

    let Some(token) = token else {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Unauthorized: Missing token" }),
        ));
    };

    if let Some(claims) = verify_puls_direct_token(&token)
        && let Some(sub) = claims.get("sub").and_then(Value::as_str)
    {
        let user_id = normalize_supabase_uid(sub);
        let raw_id = sub.strip_prefix("supabase_").unwrap_or(sub).to_string();
        let email = claims
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_string);
        return Ok(AuthenticatedUser {
            user_id,
            raw_id,
            is_web3_guest: false,
            email,
            claims,
        });
    }

    let supabase_url = std::env::var("SUPABASE_URL").unwrap_or_default();
    if let Some(claims) = verify_supabase_jwt(state, &token, &supabase_url).await
        && let Some(sub) = claims.get("sub").and_then(Value::as_str)
    {
        let user_id = normalize_supabase_uid(sub);
        let raw_id = sub.strip_prefix("supabase_").unwrap_or(sub).to_string();
        let email = claims
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_string);
        return Ok(AuthenticatedUser {
            user_id,
            raw_id,
            is_web3_guest: false,
            email,
            claims,
        });
    }

    Err((
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Unauthorized: Invalid or expired token" }),
    ))
}

/// Port of `apiKeyOrAuth`: checks `Bearer pk_live_...` or `x-api-key` first, else JWT.
pub async fn api_key_or_auth(
    state: &AppState,
    headers: &HeaderMap,
    query_user_id: Option<&str>,
    body_user_id: Option<&str>,
) -> Result<AuthenticatedUser, (StatusCode, Value)> {
    let raw_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| s.starts_with(KEY_PREFIX))
        .map(str::to_string)
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .and_then(|s| {
                    s.strip_prefix("Bearer ")
                        .or_else(|| s.strip_prefix("bearer "))
                })
                .map(str::trim)
                .filter(|s| s.starts_with(KEY_PREFIX))
                .map(str::to_string)
        });

    if let Some(key) = raw_key {
        let Some(pool) = state.pg.as_ref() else {
            return Err((
                StatusCode::UNAUTHORIZED,
                json!({ "error": "Unauthorized: API key verification requires database" }),
            ));
        };
        let key_hash = sha256_hex(key.as_bytes());
        let row: Option<(String, bool)> = sqlx::query_as(
            "SELECT user_id, COALESCE(revoked, false) FROM api_keys WHERE key_hash = $1 LIMIT 1",
        )
        .bind(&key_hash)
        .fetch_optional(pool)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Database error verifying API key" }),
            )
        })?;

        match row {
            Some((uid, false)) => {
                let pool_clone = pool.clone();
                let hash_clone = key_hash.clone();
                tokio::spawn(async move {
                    let _ =
                        sqlx::query("UPDATE api_keys SET last_used_at = NOW() WHERE key_hash = $1")
                            .bind(hash_clone)
                            .execute(&pool_clone)
                            .await;
                });
                let raw_id = uid.strip_prefix("supabase_").unwrap_or(&uid).to_string();
                return Ok(AuthenticatedUser {
                    user_id: uid,
                    raw_id,
                    is_web3_guest: false,
                    email: None,
                    claims: json!({ "apiKey": true }),
                });
            }
            _ => {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "Unauthorized: Invalid or revoked API key" }),
                ));
            }
        }
    }

    authenticate_user(state, headers, query_user_id, body_user_id, None, None).await
}

/// Port of `requireVerifiedUser` middleware.
#[allow(dead_code)]
pub fn require_verified_user(
    user: &AuthenticatedUser,
    path: &str,
) -> Result<(), (StatusCode, Value)> {
    if !user.is_web3_guest {
        return Ok(());
    }
    let exempt = path.starts_with("/api/signals/")
        || path.starts_with("/api/alpha/")
        || path.starts_with("/api/tips")
        || path.starts_with("/api/agent/");
    if exempt {
        return Ok(());
    }
    Err((
        StatusCode::FORBIDDEN,
        json!({ "error": "Sign in with Google or Email to perform write actions." }),
    ))
}

#[allow(dead_code)]
pub fn is_admin(user_id: &str) -> bool {
    let raw = std::env::var("ADMIN_USER_IDS").unwrap_or_default();
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|id| id == user_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use hmac::{Hmac, Mac};

    /// Sign a payload verbatim, keeping past `exp` values intact — used to build
    /// genuinely expired tokens for the refresh/grace tests.
    fn raw_sign(payload: &Value) -> String {
        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let b = URL_SAFE_NO_PAD.encode(payload.to_string());
        let mut mac = Hmac::<Sha256>::new_from_slice(puls_session_secret().as_bytes()).expect("hmac");
        mac.update(format!("{h}.{b}").as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{h}.{b}.{sig}")
    }

    fn sample_payload() -> Value {
        json!({
            "sub": "supabase_11111111-2222-3333-4444-555555555555",
            "email": "user@example.com",
            "user_metadata": { "full_name": "Test User" }
        })
    }

    #[test]
    fn roundtrip_signed_token_verifies_and_preserves_claims() {
        let token = sign_puls_direct_token(&sample_payload()).expect("sign token");
        let got = verify_puls_direct_token(&token).expect("verify token");
        assert_eq!(
            got.get("sub").and_then(Value::as_str),
            Some("supabase_11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(
            got.get("email").and_then(Value::as_str),
            Some("user@example.com")
        );
        let exp = got.get("exp").and_then(Value::as_u64).expect("numeric exp");
        assert!(exp > now_secs());
    }

    #[test]
    fn rejects_forged_signature_swapped_payload() {
        let token = sign_puls_direct_token(&sample_payload()).expect("sign token");
        let parts: Vec<&str> = token.split('.').collect();
        let forged =
            URL_SAFE_NO_PAD.encode(r#"{"sub":"supabase_VICTIM","email":"victim@example.com"}"#);
        let bad = format!("{}.{}.{}", parts[0], forged, parts[2]);
        assert!(verify_puls_direct_token(&bad).is_none());
    }

    #[test]
    fn rejects_legacy_literal_signed_puls_direct_signature() {
        let token = sign_puls_direct_token(&sample_payload()).expect("sign token");
        let parts: Vec<&str> = token.split('.').collect();
        let bad = format!("{}.{}.signed_puls_direct", parts[0], parts[1]);
        assert!(verify_puls_direct_token(&bad).is_none());
    }

    #[test]
    fn rejects_expired_token() {
        let secret = puls_session_secret();
        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let body_json = format!(r#"{{"sub":"supabase_x","exp":{}}}"#, now_secs() - 60);
        let b = URL_SAFE_NO_PAD.encode(body_json);
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac");
        mac.update(format!("{h}.{b}").as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        assert!(verify_puls_direct_token(&format!("{h}.{b}.{sig}")).is_none());
    }

    #[test]
    fn rejects_token_signed_with_wrong_secret() {
        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let body_json = format!(r#"{{"sub":"supabase_x","exp":{}}}"#, now_secs() + 3600);
        let b = URL_SAFE_NO_PAD.encode(body_json);
        let mut mac = Hmac::<Sha256>::new_from_slice(b"wrong-secret").expect("hmac");
        mac.update(format!("{h}.{b}").as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        assert!(verify_puls_direct_token(&format!("{h}.{b}.{sig}")).is_none());
    }

    #[test]
    fn rejects_garbage_and_missing_parts() {
        assert!(verify_puls_direct_token("").is_none());
        assert!(verify_puls_direct_token("not-a-jwt").is_none());
        assert!(verify_puls_direct_token("a.b").is_none());
    }

    #[tokio::test]
    async fn supabase_jwt_rejects_alg_none_and_empty_inputs() {
        let state = AppState::from_env().await;
        let h_none = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let body_json = format!(
            r#"{{"sub":"supabase_VICTIM","email":"v@x.y","exp":{}}}"#,
            now_secs() + 9999
        );
        let b = URL_SAFE_NO_PAD.encode(body_json);
        assert!(
            verify_supabase_jwt(
                &state,
                &format!("{h_none}.{b}."),
                "https://example.supabase.co"
            )
            .await
            .is_none()
        );
        assert!(
            verify_supabase_jwt(&state, "", "https://example.supabase.co")
                .await
                .is_none()
        );
        assert!(verify_supabase_jwt(&state, "a.b.c", "").await.is_none());

        let h_es = URL_SAFE_NO_PAD.encode(r#"{"alg":"ES256","kid":"nope"}"#);
        let fake_sig = URL_SAFE_NO_PAD.encode([0u8; 64]);
        assert!(
            verify_supabase_jwt(
                &state,
                &format!("{h_es}.{b}.{fake_sig}"),
                "https://example.supabase.co"
            )
            .await
            .is_none()
        );
    }

    #[test]
    fn direct_token_grace_window_allows_recent_expiry_and_rejects_old_or_forged() {
        let now = now_secs();
        // Raw signature keeps the past `exp` intact — `sign_puls_direct_token`
        // deliberately restamps expired claims and cannot produce this token.
        let recently_expired = raw_sign(&json!({
            "sub": "supabase_grace_user",
            "iat": now.saturating_sub(3600),
            "exp": now.saturating_sub(120),
        }));
        // Strictly expired for regular API auth:
        assert!(verify_puls_direct_token(&recently_expired).is_none());
        // Accepted within 14-day refresh grace window:
        let claims = verify_puls_direct_token_with_grace(&recently_expired, 14 * 24 * 3600)
            .expect("within grace");
        assert_eq!(claims["sub"], "supabase_grace_user");
        // Rejected when grace window is smaller than expiry delta:
        assert!(verify_puls_direct_token_with_grace(&recently_expired, 60).is_none());
        // Tampered signature must always be rejected even with grace window:
        let tampered = format!("{recently_expired}x");
        assert!(verify_puls_direct_token_with_grace(&tampered, 14 * 24 * 3600).is_none());
    }

    #[test]
    fn refresh_reissues_expired_token_with_future_expiry() {
        let now = now_secs();
        let expired = raw_sign(&json!({
            "sub": "user_1",
            "email": "a@b.c",
            "iat": now.saturating_sub(7200),
            "exp": now.saturating_sub(3600),
        }));
        let claims = verify_puls_direct_token_with_grace(&expired, 14 * 24 * 3600)
            .expect("expired token inside the grace window");
        let fresh = sign_puls_direct_token(&freshen_direct_payload(&claims, 30 * 24 * 3600))
            .expect("sign refreshed token");
        let got = verify_puls_direct_token(&fresh).expect("refreshed token must authenticate");
        assert_eq!(got["sub"], "user_1");
        assert_eq!(got["email"], "a@b.c");
        assert!(
            got["exp"].as_u64().expect("exp")
                > now_secs() + 29 * 24 * 3600,
            "refreshed token must live for ~30 days"
        );
    }

    #[test]
    fn signer_never_emits_already_expired_token() {
        let now = now_secs();
        let token = sign_puls_direct_token(&json!({
            "sub": "user_2",
            "iat": now.saturating_sub(7200),
            "exp": now.saturating_sub(3600),
        }))
        .expect("sign");
        assert!(verify_puls_direct_token(&token).is_some());
    }
}
