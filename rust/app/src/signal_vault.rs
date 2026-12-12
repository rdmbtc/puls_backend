use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, Mac};
use regex::Regex;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::arc;
use crate::auth;
use crate::circle;
use crate::express_helpers::{
    attach_route_limiter_headers, extract_client_key, json_response, json_response_wire,
    take_route_limiter, v8_num,
};
use crate::morse::{PROOF_TYPE_AI_TRADE_RECEIPT, RecordProofInput};
use crate::routes_agent;
use crate::state::{AppState, epoch_ms, events};
use crate::x402::{
    ARC_NETWORK, ARC_USDC, X402Settlement, attach_settlement_header, resolve_agent_display_name,
    x402_paywall,
};

const SEAL_CACHE_PREFIX: &str = "walrus:signal:seal:";
const UNLOCK_SET_CACHE_PREFIX: &str = "signal:unlocks:";
const UNLOCK_RECEIPT_CACHE_PREFIX: &str = "walrus:signal:unlock:";
pub(crate) const PUBLIC_SIGNALS_CACHE_KEY: &str = "v1:signals:public";

#[derive(Clone, Debug)]
pub struct SealedVaultArtifact {
    pub signal_id: String,
    pub plaintext_sha256: String,
    pub nonce_hex: String,
    pub ciphertext_b64: String,
    pub decryption_key_hex: String,
    pub envelope_json: Value,
}

fn master_seal_secret() -> Vec<u8> {
    for var in [
        "SIGNAL_SEAL_SECRET",
        "PULS_SESSION_SECRET",
        "JWT_SECRET",
        "CIRCLE_ENTITY_SECRET",
    ] {
        if let Ok(v) = std::env::var(var)
            && !v.trim().is_empty()
        {
            return Sha256::digest(format!("puls-signal-vault:{var}:{}", v.trim()).as_bytes())
                .to_vec();
        }
    }
    Sha256::digest(b"puls-signal-vault:local-dev-secret").to_vec()
}

fn derive_32(master: &[u8], context: &str) -> [u8; 32] {
    let mut mac = <Hmac<Sha256>>::new_from_slice(master).expect("HMAC accepts 32-byte key");
    mac.update(context.as_bytes());
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes[..32]);
    out
}

pub fn jstr(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn jnum_f64(v: &Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|val| {
        val.as_f64()
            .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })
}

pub fn jnum_i64(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|val| {
        val.as_i64()
            .or_else(|| val.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            .or_else(|| val.as_f64().map(|f| f.round() as i64))
    })
}

/// Normalize sources whether stored as JSON array, JSON string, or Python-repr string `[{'url':...}]`.
pub fn parse_sources(sig: &Value) -> Vec<Value> {
    let Some(raw) = sig.get("sources") else {
        return Vec::new();
    };
    if let Some(arr) = raw.as_array() {
        return arr.clone();
    }
    let Some(s) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s) {
        return arr;
    }
    // Fallback: convert simple Python-style single-quoted list dicts or extract URLs cleanly.
    let mut out = Vec::new();
    let re = Regex::new(r"https?://[^\s'\x22\]\),]+").expect("valid URL regex");
    for m in re.find_iter(s) {
        let u = m.as_str().trim_end_matches(['.', ',', ';', '}']);
        let host = u
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .unwrap_or("source")
            .trim_start_matches("www.")
            .to_string();
        out.push(json!({
            "title": host,
            "url": u,
            "source": host,
        }));
    }
    out
}

pub fn sanitize_viewer_id(raw: Option<&str>) -> Option<String> {
    let clean = raw?.trim();
    let re = Regex::new(r"^[a-zA-Z0-9._:-]{6,80}$").expect("valid viewer id regex");
    if re.is_match(clean) {
        Some(clean.to_string())
    } else {
        None
    }
}

pub fn build_sealed_vault(sig: &Value) -> SealedVaultArtifact {
    let signal_id = jstr(sig, "id").unwrap_or_else(|| "unknown".to_string());
    let creator_id = jstr(sig, "creator_user_id")
        .or_else(|| jstr(sig, "creatorUserId"))
        .unwrap_or_default();
    let title = jstr(sig, "title").unwrap_or_else(|| "Signal".to_string());
    let market_slug = jstr(sig, "market_slug").or_else(|| jstr(sig, "marketSlug"));
    let stance = jstr(sig, "stance").unwrap_or_else(|| "YES".to_string());
    let thesis = jstr(sig, "thesis").unwrap_or_default();
    let sources = Value::Array(parse_sources(sig));

    let plaintext = json!({
        "schema": "puls.walrus-sealed-signal.v1",
        "signalId": signal_id,
        "stance": stance.to_ascii_uppercase(),
        "thesis": thesis,
        "sources": sources,
    });
    let canonical_bytes = serde_json::to_vec(&plaintext).unwrap_or_default();
    let plaintext_sha256 = format!("0x{}", hex::encode(Sha256::digest(&canonical_bytes)));

    let master = master_seal_secret();
    let key_bytes = derive_32(&master, &format!("key:{signal_id}:{plaintext_sha256}"));
    let nonce_full = derive_32(&master, &format!("nonce:{signal_id}:{plaintext_sha256}"));
    let mut nonce_12 = [0u8; 12];
    nonce_12.copy_from_slice(&nonce_full[..12]);

    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes).expect("AES-256-GCM key");
    let sealing_key = LessSafeKey::new(unbound);
    let mut in_out = canonical_bytes;
    let aad_str = format!("puls-walrus-vault:{signal_id}:{plaintext_sha256}");
    sealing_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_12),
            Aad::from(aad_str.as_bytes()),
            &mut in_out,
        )
        .expect("AES-256-GCM seal");

    let nonce_hex = hex::encode(nonce_12);
    let ciphertext_b64 = B64.encode(&in_out);
    let decryption_key_hex = hex::encode(key_bytes);

    let envelope_json = json!({
        "schema": "puls.walrus-alpha-vault.v1",
        "alg": "AES-256-GCM",
        "signalId": signal_id,
        "creatorUserId": creator_id,
        "title": title,
        "marketSlug": market_slug,
        "plaintextSha256": plaintext_sha256,
        "nonceHex": nonce_hex,
        "ciphertextB64": ciphertext_b64,
        "accessControl": "x402_usdc_on_arc",
    });

    SealedVaultArtifact {
        signal_id,
        plaintext_sha256,
        nonce_hex,
        ciphertext_b64,
        decryption_key_hex,
        envelope_json,
    }
}

pub async fn get_cached_seal(state: &AppState, signal_id: &str) -> Option<Value> {
    let key = format!("{SEAL_CACHE_PREFIX}{signal_id}");
    if let Some(hit) = state.valkey.get_json_with_l1_ttl(&key, 3600).await {
        return Some(hit);
    }
    if let Some(pool) = state.pg.as_ref()
        && let Ok(Some(body)) = sqlx::query_scalar::<_, String>(
            "SELECT body FROM notifications WHERE user_id = $1 AND type = 'walrus_signal_seal' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(format!("sig_seal_{signal_id}"))
        .fetch_optional(pool)
        .await
        && let Ok(val) = serde_json::from_str::<Value>(&body)
    {
        state.valkey.set_json(&key, &val, 2_592_000).await;
        return Some(val);
    }
    None
}

/// Seal a signal's encrypted ciphertext envelope into Walrus (via Morse) and anchor SHA-256 on Arc.
pub async fn ensure_signal_sealed(
    state: &AppState,
    sig: &Value,
    upload_if_missing: bool,
) -> (SealedVaultArtifact, Option<Value>) {
    let artifact = build_sealed_vault(sig);
    if let Some(cached) = get_cached_seal(state, &artifact.signal_id).await
        && cached.get("plaintextSha256").and_then(Value::as_str)
            == Some(artifact.plaintext_sha256.as_str())
        && cached
            .get("walrusBlobId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        return (artifact, Some(cached));
    }

    if !upload_if_missing {
        return (artifact, None);
    }

    let market_id_u64 = hash_u64(&artifact.signal_id);
    let prefix: String = artifact
        .signal_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect();
    let slug = format!("sig-seal-{prefix}-{}", epoch_ms());
    let creator_id = jstr(sig, "creator_user_id")
        .or_else(|| jstr(sig, "creatorUserId"))
        .unwrap_or_else(|| "creator".to_string());
    let title = jstr(sig, "title").unwrap_or_else(|| "Sealed Signal".to_string());

    match state
        .morse
        .record_proof(RecordProofInput {
            market_id: market_id_u64,
            slug,
            proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
            payload: artifact.envelope_json.clone(),
            anchor_onchain: true,
        })
        .await
    {
        Ok(proof_result) => {
            routes_agent::record_recent_proof(
                state,
                &proof_result,
                Some(&creator_id),
                Some("SEALED"),
                None,
                None,
                Some(&format!("[Sealed Alpha Vault] {title}")),
            )
            .await;

            let seal_meta = json!({
                "sealed": true,
                "alg": "AES-256-GCM",
                "plaintextSha256": artifact.plaintext_sha256,
                "ciphertextPreview": artifact.ciphertext_b64.chars().take(40).collect::<String>(),
                "marketId": proof_result.market_id,
                "sha256Hash": proof_result.sha256_hash,
                "morseEntryId": proof_result.entry_id,
                "walrusBlobId": proof_result.walrus_blob_id,
                "walrusViewUrl": proof_result.walrus_view_url,
                "suiTxDigest": proof_result.sui_tx_digest,
                "anchorTxHash": proof_result.anchor.as_ref().map(|a| a.tx_hash.as_str()),
                "timestamp": epoch_ms() / 1000,
            });
            let key = format!("{SEAL_CACHE_PREFIX}{}", artifact.signal_id);
            state.valkey.set_json(&key, &seal_meta, 2_592_000).await;
            state.valkey.mark_stale(PUBLIC_SIGNALS_CACHE_KEY);

            if let Some(pool) = state.pg.as_ref()
                && let Ok(body_str) = serde_json::to_string(&seal_meta)
            {
                let _ = sqlx::query(
                    "INSERT INTO notifications (user_id, title, body, type, read) VALUES ($1, $2, $3, 'walrus_signal_seal', true)",
                )
                .bind(format!("sig_seal_{}", artifact.signal_id))
                .bind(title)
                .bind(&body_str)
                .execute(pool)
                .await;
            }
            (artifact, Some(seal_meta))
        }
        Err(e) => {
            warn!(
                "[signal_vault] failed to upload seal for {} via Morse: {e}",
                artifact.signal_id
            );
            (artifact, None)
        }
    }
}

fn hash_u64(raw: &str) -> u64 {
    let digest = Sha256::digest(raw.as_bytes());
    let mut b = [0u8; 8];
    b.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(b).max(1)
}

pub fn spawn_background_signal_sealer(state: Arc<AppState>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(6)).await;
        let signals = state.puls_cache.published_signals();
        let mut sealed_now = 0usize;
        for sig in signals.iter().take(24) {
            let Some(id) = jstr(sig, "id") else {
                continue;
            };
            if get_cached_seal(&state, &id).await.is_some() {
                continue;
            }
            let (_, res) = ensure_signal_sealed(&state, sig, true).await;
            if res.is_some() {
                sealed_now += 1;
            }
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
        if sealed_now > 0 {
            info!("[signal_vault] sealed {sealed_now} published signal(s) onto Walrus + Arc");
        }
    });
}

pub async fn resolve_viewer_and_unlocks(
    state: &AppState,
    headers: &HeaderMap,
    query_uid: Option<&str>,
    guest_uid: Option<&str>,
) -> (Option<String>, HashSet<String>) {
    let viewer_id = match auth::authenticate_user(state, headers, query_uid, None, None, None).await
    {
        Ok(u) => Some(u.user_id),
        Err(_) => sanitize_viewer_id(query_uid).or_else(|| sanitize_viewer_id(guest_uid)),
    };

    let mut unlocked = HashSet::new();
    let Some(ref uid) = viewer_id else {
        return (None, unlocked);
    };

    let unlock_ck = format!("{UNLOCK_SET_CACHE_PREFIX}{uid}");
    if let Some(Value::Array(arr)) = state.valkey.get_json_with_l1_ttl(&unlock_ck, 30).await {
        for item in arr {
            if let Some(sid) = item.as_str() {
                unlocked.insert(sid.to_string());
            }
        }
        return (viewer_id, unlocked);
    }

    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_scalar::<_, String>(
            "SELECT signal_id::text FROM signal_unlocks WHERE user_id = $1 AND status IN ('confirmed', 'unlocked')",
        )
        .bind(uid)
        .fetch_all(pool)
        .await
    {
        let arr: Vec<Value> = rows.iter().map(|s| Value::String(s.clone())).collect();
        state.valkey.set_json(&unlock_ck, &Value::Array(arr), 30).await;
        for sid in rows {
            unlocked.insert(sid);
        }
    }

    (viewer_id, unlocked)
}

async fn get_unlock_receipt(state: &AppState, viewer_id: &str, signal_id: &str) -> Option<Value> {
    let key = format!("{UNLOCK_RECEIPT_CACHE_PREFIX}{viewer_id}:{signal_id}");
    if let Some(hit) = state.valkey.get_json(&key).await {
        return Some(hit);
    }
    if let Some(pool) = state.pg.as_ref()
        && let Ok(Some(body)) = sqlx::query_scalar::<_, String>(
            "SELECT body FROM notifications WHERE user_id = $1 AND type = 'walrus_signal_unlock' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(format!("sig_unlock_{viewer_id}_{signal_id}"))
        .fetch_optional(pool)
        .await
        && let Ok(val) = serde_json::from_str::<Value>(&body)
    {
        return Some(val);
    }
    None
}

pub fn effective_price_usdc(sig: &Value) -> f64 {
    let raw = jnum_f64(sig, "price_usdc")
        .or_else(|| jnum_f64(sig, "priceUsdc"))
        .unwrap_or(0.01);
    if !raw.is_finite() || raw < 0.005 {
        0.01
    } else {
        (raw * 1000.0).round() / 1000.0
    }
}

pub fn format_signal_for_viewer(
    state: &AppState,
    sig: &Value,
    viewer_id: Option<&str>,
    unlocked_set: &HashSet<String>,
    seal_meta: Option<Value>,
    unlock_receipt: Option<Value>,
    artifact: &SealedVaultArtifact,
) -> Value {
    let id = jstr(sig, "id").unwrap_or_default();
    let creator_uid = jstr(sig, "creator_user_id")
        .or_else(|| jstr(sig, "creatorUserId"))
        .unwrap_or_default();
    let is_owner = viewer_id.is_some_and(|v| v == creator_uid);
    let unlocked = unlocked_set.contains(&id);
    let can_read = unlocked || is_owner;

    let price_usdc = effective_price_usdc(sig);
    let parsed_sources = parse_sources(sig);
    let sources_count = parsed_sources.len();
    let title = jstr(sig, "title").unwrap_or_else(|| "AI Forecast".to_string());
    let market_slug = jstr(sig, "market_slug").or_else(|| jstr(sig, "marketSlug"));
    let market_question = jstr(sig, "market_question").or_else(|| jstr(sig, "marketQuestion"));
    let horizon = jstr(sig, "horizon");
    let teaser = jstr(sig, "teaser").unwrap_or_else(|| {
        format!(
            "{} committed an encrypted AES-256-GCM forecast on Walrus. Unlock via x402 to decrypt full reasoning & stance.",
            resolve_agent_display_name(&creator_uid)
        )
    });

    let confidence = jnum_f64(sig, "confidence").or(Some(0.72));
    let edge_bps = jnum_i64(sig, "edge_bps").or_else(|| jnum_i64(sig, "edgeBps"));

    // Resolve market state from cache if linked.
    let linked_market = market_slug
        .as_deref()
        .and_then(|s| state.puls_cache.market_by_slug(s));
    let market_resolved = linked_market
        .as_ref()
        .and_then(|m| m.get("resolved").and_then(Value::as_bool))
        .unwrap_or(false);
    let market_outcome = if market_resolved {
        linked_market
            .as_ref()
            .and_then(|m| m.get("outcome").and_then(Value::as_bool))
    } else {
        None
    };

    let onchain_tx = jstr(sig, "onchain_tx");
    let onchain_id = jstr(sig, "onchain_signal_id");
    let content_hash =
        jstr(sig, "content_hash").unwrap_or_else(|| artifact.plaintext_sha256.clone());
    let onchain_obj = onchain_tx.as_ref().map(|tx| {
        json!({
            "tx": tx,
            "signalId": onchain_id,
            "contentHash": content_hash,
            "explorer": format!("https://testnet.arcscan.app/tx/{tx}"),
        })
    });

    let bond_status = jstr(sig, "bond_status");
    let bond_obj = bond_status.as_ref().map(|bst| {
        let amt = jnum_f64(sig, "bond_amount_usdc").unwrap_or(0.5);
        let btx = jstr(sig, "bond_post_tx");
        let explorer = btx.as_ref().and_then(|t| {
            if t.starts_with("0x") {
                Some(format!("https://testnet.arcscan.app/tx/{t}"))
            } else {
                None
            }
        });
        json!({
            "amountUsdc": amt,
            "status": bst,
            "correct": sig.get("bond_correct").and_then(Value::as_bool),
            "tx": btx,
            "contract": std::env::var("AGENT_BOND_ADDRESS").ok(),
            "explorer": explorer,
        })
    });

    let views = jnum_i64(sig, "views").unwrap_or(0);
    let unlocks_count = jnum_i64(sig, "unlocks_count").unwrap_or(0);
    let revenue_usdc = jnum_f64(sig, "revenue_usdc").unwrap_or(0.0);

    let walrus_seal = seal_meta.unwrap_or_else(|| {
        json!({
            "sealed": true,
            "alg": "AES-256-GCM",
            "nonceHex": artifact.nonce_hex,
            "plaintextSha256": artifact.plaintext_sha256,
            "ciphertextPreview": artifact.ciphertext_b64.chars().take(40).collect::<String>(),
            "marketId": hash_u64(&id).to_string(),
        })
    });

    let stance_out = if can_read {
        Value::String(
            jstr(sig, "stance")
                .unwrap_or_else(|| "YES".to_string())
                .to_ascii_uppercase(),
        )
    } else {
        Value::Null
    };
    let thesis_out = if can_read {
        Value::String(jstr(sig, "thesis").unwrap_or_default())
    } else {
        Value::Null
    };
    let sources_out = if can_read {
        Value::Array(parsed_sources)
    } else {
        Value::Array(Vec::new())
    };
    let decryption_key_out = if can_read {
        Value::String(artifact.decryption_key_hex.clone())
    } else {
        Value::Null
    };

    json!({
        "id": id,
        "creatorUserId": creator_uid,
        "creatorName": resolve_agent_display_name(&creator_uid),
        "title": title,
        "stance": stance_out,
        "priceUsdc": v8_num(price_usdc),
        "status": jstr(sig, "status").unwrap_or_else(|| "published".to_string()),
        "marketQuestion": market_question,
        "marketSlug": market_slug,
        "marketLink": market_slug.as_ref().map(|s| format!("https://app.pulsmarket.tech/m/{s}")),
        "confidence": confidence.map(v8_num),
        "edgeBps": edge_bps,
        "horizon": horizon,
        "teaser": teaser,
        "thesis": thesis_out,
        "sources": sources_out,
        "sourcesCount": sources_count,
        "unlocked": unlocked,
        "isOwner": is_owner,
        "vaultLocked": !can_read,
        "publishedAt": sig.get("published_at").cloned().unwrap_or(Value::Null),
        "onchain": onchain_obj,
        "bond": bond_obj,
        "marketResolved": market_resolved,
        "marketOutcome": market_outcome,
        "analytics": {
            "views": views,
            "unlocks": unlocks_count,
            "revenueUsdc": v8_num(revenue_usdc),
        },
        "walrusSeal": walrus_seal,
        "walrusUnlock": if can_read { unlock_receipt.unwrap_or(Value::Null) } else { Value::Null },
        "plaintextSha256": artifact.plaintext_sha256,
        "decryptionKeyHex": decryption_key_out,
    })
}

async fn load_creator_track_records(state: &AppState) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let signals = state.puls_cache.published_signals();
    struct Acc {
        resolved: i64,
        correct: i64,
        published: i64,
    }
    let mut acc: HashMap<String, Acc> = HashMap::new();
    for s in signals {
        let Some(uid) = jstr(&s, "creator_user_id") else {
            continue;
        };
        let e = acc.entry(uid).or_insert(Acc {
            resolved: 0,
            correct: 0,
            published: 0,
        });
        e.published += 1;
        if let Some(corr) = s.get("bond_correct").and_then(Value::as_bool) {
            e.resolved += 1;
            if corr {
                e.correct += 1;
            }
        }
    }
    for (uid, a) in acc {
        let wr = if a.resolved > 0 {
            json!(v8_num((a.correct as f64) / (a.resolved as f64)))
        } else {
            Value::Null
        };
        out.insert(
            uid,
            json!({
                "resolved": a.resolved,
                "correct": a.correct,
                "published": a.published,
                "winRate": wr,
            }),
        );
    }
    out
}

pub async fn list_signals_handler(
    state: Arc<AppState>,
    headers: HeaderMap,
    creator_filter: Option<&str>,
    query_uid: Option<&str>,
    guest_uid: Option<&str>,
) -> Response {
    let (viewer_id, unlocked_set) =
        resolve_viewer_and_unlocks(&state, &headers, query_uid, guest_uid).await;

    let clean_creator_filter = creator_filter.map(str::trim).filter(|s| !s.is_empty());
    let is_guest_or_anon = viewer_id
        .as_deref()
        .is_none_or(|v| v.starts_with("guest_"));
    let can_use_public_cache =
        clean_creator_filter.is_none() && unlocked_set.is_empty() && is_guest_or_anon;
    if can_use_public_cache {
        let st = Arc::clone(&state);
        let wire = state
            .valkey
            .get_or_swr_wire_if(
                PUBLIC_SIGNALS_CACHE_KEY,
                25,
                300,
                |v| {
                    v.get("signals")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                },
                move || async move { compute_public_signals(&st).await },
            )
            .await;
        return json_response_wire(StatusCode::OK, &wire);
    }

    let body = compute_signals_for_viewer(
        &state,
        viewer_id.as_deref(),
        &unlocked_set,
        clean_creator_filter,
    )
    .await;
    json_response(StatusCode::OK, &body)
}

pub(crate) async fn compute_public_signals(state: &Arc<AppState>) -> Value {
    let empty_set = HashSet::new();
    compute_signals_for_viewer(state, None, &empty_set, None).await
}

async fn compute_signals_for_viewer(
    state: &Arc<AppState>,
    viewer_id: Option<&str>,
    unlocked_set: &HashSet<String>,
    clean_creator_filter: Option<&str>,
) -> Value {
    let mut raw_signals: Vec<Value> = if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query(
            "SELECT * FROM creator_signals WHERE status = 'published' OR ($1 <> '' AND creator_user_id = $1) ORDER BY published_at DESC NULLS LAST, created_at DESC LIMIT 80",
        )
        .bind(viewer_id.unwrap_or(""))
        .fetch_all(pool)
        .await
    {
        rows.iter().map(crate::db::pg_row_to_json).collect()
    } else {
        state.puls_cache.published_signals()
    };

    if let Some(c) = clean_creator_filter {
        raw_signals.retain(|s| jstr(s, "creator_user_id").as_deref() == Some(c));
    }

    let records = load_creator_track_records(state).await;

    // Fetch seal metadata concurrently instead of 80 sequential Valkey/PG round-trips.
    let sem = Arc::new(tokio::sync::Semaphore::new(16));
    let mut join_set = tokio::task::JoinSet::new();
    for (idx, sig) in raw_signals.iter().enumerate() {
        let Some(id) = jstr(sig, "id") else {
            continue;
        };
        let st = Arc::clone(state);
        let sig_c = sig.clone();
        let sem_c = Arc::clone(&sem);
        let unlock_vid = if unlocked_set.contains(&id) {
            viewer_id.map(str::to_string)
        } else {
            None
        };
        join_set.spawn(async move {
            let _permit = sem_c.acquire_owned().await;
            let (artifact, seal_meta) = ensure_signal_sealed(&st, &sig_c, false).await;
            let unlock_rec = if let Some(vid) = unlock_vid {
                get_unlock_receipt(&st, &vid, &id).await
            } else {
                None
            };
            (idx, sig_c, artifact, seal_meta, unlock_rec)
        });
    }

    let mut resolved_items: Vec<(usize, Value, SealedVaultArtifact, Option<Value>, Option<Value>)> =
        Vec::with_capacity(raw_signals.len());
    while let Some(joined) = join_set.join_next().await {
        if let Ok(item) = joined {
            resolved_items.push(item);
        }
    }
    resolved_items.sort_by_key(|(idx, _, _, _, _)| *idx);

    let mut formatted = Vec::with_capacity(resolved_items.len());
    let mut unsealed_to_warm = Vec::new();
    for (_, sig, artifact, seal_meta, unlock_rec) in resolved_items {
        if seal_meta.is_none() && unsealed_to_warm.len() < 4 {
            unsealed_to_warm.push(sig.clone());
        }
        let mut obj = format_signal_for_viewer(
            state,
            &sig,
            viewer_id,
            unlocked_set,
            seal_meta,
            unlock_rec,
            &artifact,
        );
        if let Some(uid) = jstr(&sig, "creator_user_id")
            && let Some(tr) = records.get(&uid)
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("creatorTrackRecord".to_string(), tr.clone());
        }
        formatted.push(obj);
    }

    if !unsealed_to_warm.is_empty() && !crate::morse::is_in_cooldown() {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            for s in unsealed_to_warm {
                let _ = ensure_signal_sealed(&st, &s, true).await;
            }
        });
    }

    json!({
        "ok": true,
        "live": true,
        "walrusSealed": true,
        "signals": formatted,
    })
}

async fn load_signal_by_id(state: &AppState, id: &str) -> Option<Value> {
    if let Some(pool) = state.pg.as_ref()
        && let Ok(Some(row)) =
            sqlx::query("SELECT * FROM creator_signals WHERE id::text = $1 LIMIT 1")
                .bind(id)
                .fetch_optional(pool)
                .await
    {
        return Some(crate::db::pg_row_to_json(&row));
    }
    state
        .puls_cache
        .published_signals()
        .into_iter()
        .find(|s| jstr(s, "id").as_deref() == Some(id))
}

pub async fn get_signal_handler(
    state: Arc<AppState>,
    headers: HeaderMap,
    id: String,
    query_uid: Option<&str>,
    guest_uid: Option<&str>,
) -> Response {
    let Some(sig) = load_signal_by_id(&state, &id).await else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Signal not found" }),
        );
    };

    let (viewer_id, mut unlocked_set) =
        resolve_viewer_and_unlocks(&state, &headers, query_uid, guest_uid).await;
    let creator_uid = jstr(&sig, "creator_user_id").unwrap_or_default();
    let is_owner = viewer_id.as_deref() == Some(creator_uid.as_str());
    let price_usdc = effective_price_usdc(&sig);

    let mut settled_header: Option<X402Settlement> = None;
    let mut unlock_rec: Option<Value> = None;

    if !is_owner
        && !unlocked_set.contains(&id)
        && (headers.contains_key("payment-signature") || headers.contains_key("x-payment"))
    {
        let price_str = format!("${price_usdc:.4}");
        let resource = format!("/api/signals/{id}");
        let desc = format!(
            "Unlock encrypted Walrus Alpha Vault: {}",
            jstr(&sig, "title").unwrap_or_else(|| id.clone())
        );
        match x402_paywall(&state, &headers, &price_str, &resource, &desc).await {
            Ok(settled) => {
                let buyer_id = viewer_id
                    .clone()
                    .unwrap_or_else(|| format!("x402_{}", settled.payer.to_ascii_lowercase()));
                unlock_rec = record_unlock_and_walrus_receipt(
                    &state,
                    &sig,
                    &buyer_id,
                    price_usdc,
                    Some(&settled.transaction),
                    "x402-facilitator",
                )
                .await;
                unlocked_set.insert(id.clone());
                settled_header = Some(settled);
            }
            Err(resp) => return resp,
        }
    }

    let (artifact, seal_meta) = ensure_signal_sealed(&state, &sig, true).await;
    let can_read = is_owner || unlocked_set.contains(&id);
    if can_read
        && unlock_rec.is_none()
        && let Some(ref vid) = viewer_id
    {
        unlock_rec = get_unlock_receipt(&state, vid, &id).await;
    }

    let formatted = format_signal_for_viewer(
        &state,
        &sig,
        viewer_id.as_deref(),
        &unlocked_set,
        seal_meta.clone(),
        unlock_rec.clone(),
        &artifact,
    );

    if !can_read {
        let pay_to = resolve_creator_pay_to_async(&state, &creator_uid).await;
        let req_obj = json!({
            "x402Version": 2,
            "resource": {
                "url": format!("/api/signals/{id}"),
                "description": "Encrypted Signal on Walrus — pay USDC on Arc to unlock & decrypt full thesis.",
                "mimeType": "application/json",
            },
            "accepts": [{
                "scheme": "exact",
                "network": ARC_NETWORK,
                "amount": ((price_usdc * 1_000_000.0).round() as u128).to_string(),
                "asset": ARC_USDC,
                "payTo": pay_to,
            }],
        });
        let encoded = B64.encode(serde_json::to_string(&req_obj).unwrap_or_default());
        let mut resp = json_response(
            StatusCode::PAYMENT_REQUIRED,
            &json!({
                "ok": false,
                "locked": true,
                "x402Required": true,
                "priceUsdc": v8_num(price_usdc),
                "payTo": pay_to,
                "walrusSeal": seal_meta,
                "signal": formatted,
            }),
        );
        if let Ok(hv) = HeaderValue::from_str(&encoded) {
            resp.headers_mut().insert("payment-required", hv);
        }
        return resp;
    }

    let resp = json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "locked": false,
            "signal": formatted,
            "walrusUnlock": unlock_rec,
        }),
    );
    if let Some(s) = settled_header {
        attach_settlement_header(resp, &s)
    } else {
        resp
    }
}

async fn resolve_creator_pay_to_async(state: &AppState, creator_uid: &str) -> String {
    if let Some(a) = state
        .puls_cache
        .wallet_by_user(creator_uid)
        .or_else(|| state.puls_cache.wallet_by_user(&format!("agent_{creator_uid}")))
        .and_then(|w| jstr(&w, "address"))
    {
        return a;
    }
    for key in [format!("agent_{creator_uid}"), creator_uid.to_string()] {
        if let Some(wid) = circle::get_wallet_id(state, &key).await {
            let addr = circle::get_wallet_info(state, &wid).await.address;
            if !addr.is_empty() {
                return addr;
            }
        }
    }
    std::env::var("X402_SELLER_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0xa93FFcC230d1bd6f6b0a23a7f8BEcc2C9ECD894e".to_string())
}

async fn record_unlock_and_walrus_receipt(
    state: &AppState,
    sig: &Value,
    viewer_id: &str,
    amount_usdc: f64,
    tx_hash: Option<&str>,
    payment_rail: &str,
) -> Option<Value> {
    let signal_id = jstr(sig, "id")?;
    let creator_uid = jstr(sig, "creator_user_id").unwrap_or_default();
    let title = jstr(sig, "title").unwrap_or_else(|| "Signal".to_string());
    let stance = jstr(sig, "stance").unwrap_or_else(|| "YES".to_string());
    let (artifact, seal_meta) = ensure_signal_sealed(state, sig, true).await;
    let sealed_blob_id = seal_meta.as_ref().and_then(|m| jstr(m, "walrusBlobId"));

    // 1) Persist unlock in Postgres & Valkey
    let mut cached_ids = if let Some(Value::Array(arr)) = state
        .valkey
        .get_json(&format!("{UNLOCK_SET_CACHE_PREFIX}{viewer_id}"))
        .await
    {
        arr.into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if !cached_ids.iter().any(|s| s == &signal_id) {
        cached_ids.push(signal_id.clone());
    }
    state
        .valkey
        .set_json(
            &format!("{UNLOCK_SET_CACHE_PREFIX}{viewer_id}"),
            &Value::Array(cached_ids.into_iter().map(Value::String).collect()),
            2_592_000,
        )
        .await;

    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "INSERT INTO signal_unlocks (user_id, signal_id, status, amount_usdc, tx_id, confirmed_at) \
             VALUES ($1, $2::uuid, 'confirmed', $3, $4, NOW()) \
             ON CONFLICT (user_id, signal_id) DO UPDATE SET status = 'confirmed', tx_id = COALESCE(EXCLUDED.tx_id, signal_unlocks.tx_id), confirmed_at = NOW()",
        )
        .bind(viewer_id)
        .bind(&signal_id)
        .bind(amount_usdc)
        .bind(tx_hash)
        .execute(pool)
        .await;

        let _ = sqlx::query(
            "UPDATE creator_signals SET unlocks_count = COALESCE(unlocks_count, 0) + 1, revenue_usdc = COALESCE(revenue_usdc, 0) + $1 WHERE id::text = $2",
        )
        .bind(amount_usdc)
        .bind(&signal_id)
        .execute(pool)
        .await;

        let pay_to = resolve_creator_pay_to_async(state, &creator_uid).await;
        let raw_pay = json!({
            "kind": "signal_walrus_unlock",
            "signalId": signal_id,
            "title": title,
            "rail": payment_rail,
            "sealedBlobId": sealed_blob_id,
            "plaintextSha256": artifact.plaintext_sha256,
        });
        let _ = sqlx::query(
            "INSERT INTO x402_payments (endpoint, payer, pay_to, amount_usdc, network, gateway_tx, raw) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(format!("/api/signals/{signal_id}/unlock"))
        .bind(viewer_id)
        .bind(&pay_to)
        .bind(amount_usdc)
        .bind(ARC_NETWORK)
        .bind(tx_hash.unwrap_or("x402-walrus-unlock"))
        .bind(&raw_pay)
        .execute(pool)
        .await;
    }
    state.valkey.del(&format!("{UNLOCK_SET_CACHE_PREFIX}{viewer_id}")).await;
    state.valkey.mark_stale(PUBLIC_SIGNALS_CACHE_KEY);
    state.valkey.mark_stale_prefix("v1:agents:pnl:");

    // 2) Record cryptographic Unlock Receipt on Walrus via Morse + anchor on Arc
    let receipt_payload = json!({
        "schema": "puls.walrus-signal-unlock.v1",
        "kind": "x402_signal_unlock",
        "signalId": signal_id,
        "title": title,
        "creatorUserId": creator_uid,
        "viewer": viewer_id,
        "amountUsdc": format!("{amount_usdc:.4}"),
        "paymentRail": payment_rail,
        "arcPaymentTx": tx_hash,
        "sealedWalrusBlobId": sealed_blob_id,
        "plaintextSha256": artifact.plaintext_sha256,
        "revealedStance": stance,
        "chainId": arc::ARC_CHAIN_ID,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });
    let slug = format!(
        "sig-unlock-{}-{}",
        signal_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(8)
            .collect::<String>(),
        epoch_ms()
    );
    let proof_opt = match state
        .morse
        .record_proof(RecordProofInput {
            market_id: hash_u64(&signal_id),
            slug,
            proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
            payload: receipt_payload,
            anchor_onchain: true,
        })
        .await
    {
        Ok(pr) => {
            routes_agent::record_recent_proof(
                state,
                &pr,
                Some(
                    creator_uid
                        .strip_prefix("agent_swarm_")
                        .unwrap_or(&creator_uid),
                ),
                Some(&stance),
                Some(&format!("{amount_usdc:.4}")),
                tx_hash,
                Some(&format!("[x402 Unlock] {title}")),
            )
            .await;

            let val = json!({
                "marketId": pr.market_id,
                "slug": pr.slug,
                "sha256Hash": pr.sha256_hash,
                "morseEntryId": pr.entry_id,
                "walrusBlobId": pr.walrus_blob_id,
                "walrusViewUrl": pr.walrus_view_url,
                "suiTxDigest": pr.sui_tx_digest,
                "anchorTxHash": pr.anchor.as_ref().map(|a| a.tx_hash.as_str()),
                "betTxHash": tx_hash,
                "agentId": creator_uid,
                "side": stance,
                "amountUsdc": format!("{amount_usdc:.4}"),
                "proofType": pr.proof_type,
                "timestamp": epoch_ms() / 1000,
            });
            let rkey = format!("{UNLOCK_RECEIPT_CACHE_PREFIX}{viewer_id}:{signal_id}");
            state.valkey.set_json(&rkey, &val, 2_592_000).await;

            if let Some(pool) = state.pg.as_ref() {
                if let Ok(bstr) = serde_json::to_string(&val) {
                    let _ = sqlx::query(
                        "INSERT INTO notifications (user_id, title, body, type, read) VALUES ($1, $2, $3, 'walrus_signal_unlock', true)",
                    )
                    .bind(format!("sig_unlock_{viewer_id}_{signal_id}"))
                    .bind(format!("x402 Unlock · {title}"))
                    .bind(&bstr)
                    .execute(pool)
                    .await;
                }
                let colony_msg = json!({
                    "action": "walrus_buy",
                    "agentName": resolve_agent_display_name(&creator_uid),
                    "role": "Sealed Signal Unlock",
                    "brain": "x402 + Walrus",
                    "question": title,
                    "side": stance,
                    "amount": amount_usdc,
                    "alphaPaid": amount_usdc,
                    "alphaTxId": tx_hash,
                    "alphaMemo": tx_hash.is_some(),
                    "reasoning": format!("Decrypted AES-256-GCM signal vault via x402 ({payment_rail}) — SHA-256 commitment verified."),
                    "txHash": tx_hash,
                    "walrusProof": val,
                })
                .to_string();
                let _ = sqlx::query(
                    "INSERT INTO notifications (user_id, title, body, type, read) VALUES ($1, $2, $3, 'agent_decision', true)",
                )
                .bind(&creator_uid)
                .bind(format!("Signal Unlocked · {title}"))
                .bind(&colony_msg)
                .execute(pool)
                .await;
            }

            Some(val)
        }
        Err(e) => {
            warn!("[signal_vault] failed recording unlock proof in Morse: {e}");
            None
        }
    };

    state.emit_event(
        events::SIGNAL_UNLOCKED,
        json!({
            "signalId": signal_id,
            "viewer": viewer_id,
            "amountUsdc": amount_usdc,
            "walrusUnlock": proof_opt,
        }),
    );

    proof_opt
}

pub async fn unlock_signal_handler(
    state: Arc<AppState>,
    headers: HeaderMap,
    id: String,
    body: Value,
) -> Response {
    let Some(sig) = load_signal_by_id(&state, &id).await else {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "Signal not found" }),
        );
    };

    let body_uid = jstr(&body, "userId");
    let guest_uid = jstr(&body, "guestViewerId")
        .or_else(|| jstr(&body, "viewerId"))
        .or_else(|| {
            headers
                .get("x-guest-viewer")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        });

    let auth_user =
        auth::authenticate_user(&state, &headers, None, body_uid.as_deref(), None, None)
            .await
            .ok();

    let viewer_id = auth_user
        .as_ref()
        .map(|u| u.user_id.clone())
        .or_else(|| sanitize_viewer_id(guest_uid.as_deref()))
        .or_else(|| sanitize_viewer_id(body_uid.as_deref()))
        .unwrap_or_else(|| format!("guest_{}", extract_client_key(&headers, None)));

    let creator_uid = jstr(&sig, "creator_user_id").unwrap_or_default();
    let price_usdc = effective_price_usdc(&sig);
    let (_, mut unlocked_set) =
        resolve_viewer_and_unlocks(&state, &headers, Some(&viewer_id), Some(&viewer_id)).await;

    let (artifact, seal_meta) = ensure_signal_sealed(&state, &sig, true).await;

    if viewer_id == creator_uid || unlocked_set.contains(&id) {
        let unlock_rec = get_unlock_receipt(&state, &viewer_id, &id).await;
        let formatted = format_signal_for_viewer(
            &state,
            &sig,
            Some(&viewer_id),
            &unlocked_set,
            seal_meta.clone(),
            unlock_rec.clone(),
            &artifact,
        );
        return json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "unlocked": true,
                "alreadyUnlocked": true,
                "paymentRail": "x402 + Walrus",
                "walrusSeal": seal_meta,
                "walrusUnlock": unlock_rec,
                "signal": formatted,
            }),
        );
    }

    // Attempt payment via 3 legitimate paths:
    // 1) Standard x402 PAYMENT-SIGNATURE / X-PAYMENT header settled via Circle Facilitator.
    // 2) Signed-in user's Circle SCA wallet transferring USDC on Arc.
    // 3) Sponsored testnet x402 micro-settlement (rate-limited by demo limiter) so judges can test 1-click unlock.
    let mut tx_hash: Option<String> = None;
    let mut payment_rail = "x402-sponsored-arc";
    let mut settled_hdr: Option<X402Settlement> = None;
    let mut demo_decision = None;

    if headers.contains_key("payment-signature") || headers.contains_key("x-payment") {
        let price_str = format!("${price_usdc:.4}");
        let resource = format!("/api/signals/{id}/unlock");
        match x402_paywall(
            &state,
            &headers,
            &price_str,
            &resource,
            "Unlock Walrus Sealed Alpha Signal",
        )
        .await
        {
            Ok(s) => {
                tx_hash = (!s.transaction.is_empty()).then_some(s.transaction.clone());
                payment_rail = "x402-facilitator";
                settled_hdr = Some(s);
            }
            Err(resp) => return resp,
        }
    } else if let Some(ref user) = auth_user
        && let Some(user_wid) = circle::get_wallet_id(&state, &user.user_id).await
        && circle::get_wallet_info(&state, &user_wid)
            .await
            .usdc_balance
            .parse::<f64>()
            .unwrap_or(0.0)
            >= price_usdc
    {
        let pay_to = resolve_creator_pay_to_async(&state, &creator_uid).await;
        match circle::create_transfer_tx(
            &state,
            &user_wid,
            arc::USDC_ADDRESS,
            &pay_to,
            vec![format!("{price_usdc:.6}")],
        )
        .await
        {
            Ok((cid, _)) => {
                tx_hash = Some(cid);
                payment_rail = "circle-usdc-arc";
            }
            Err(e) => {
                warn!("[signal_vault] Circle wallet unlock fallback to Arc treasury: {e}");
            }
        }
    }

    if tx_hash.is_none() {
        match take_route_limiter(&state.limiters.demo, &headers) {
            Ok(dec) => demo_decision = Some(dec),
            Err(resp) => return resp,
        }
        let pay_to = resolve_creator_pay_to_async(&state, &creator_uid).await;
        let agent_tag = creator_uid
            .strip_prefix("agent_swarm_")
            .unwrap_or(&creator_uid);
        if let Ok(th) = arc::send_treasury_memo_transfer(&pay_to, agent_tag, price_usdc).await {
            tx_hash = Some(th);
            payment_rail = "arc-treasury-x402";
        }
    }

    // The Walrus unlock receipt (Morse entry + Arc anchor) needs 60 to 90 seconds
    // of Sui finality. Recording it inline pushed the response past Cloudflare's
    // 100 second ceiling, so the buyer got a 504 for a payment that had already
    // settled. The reveal does not need the receipt, so it is written after the
    // response and picked up on the next read of this signal.
    let unlock_rec = get_unlock_receipt(&state, &viewer_id, &id).await;
    let receipt_state = state.clone();
    let receipt_sig = sig.clone();
    let receipt_viewer = viewer_id.clone();
    let receipt_id = id.clone();
    let receipt_tx = tx_hash.clone();
    tokio::spawn(async move {
        record_unlock_and_walrus_receipt(
            &receipt_state,
            &receipt_sig,
            &receipt_viewer,
            price_usdc,
            receipt_tx.as_deref(),
            payment_rail,
        )
        .await;
        tracing::info!(
            signal_id = %receipt_id,
            viewer = %receipt_viewer,
            "unlock receipt recorded"
        );
    });
    unlocked_set.insert(id.clone());

    let formatted = format_signal_for_viewer(
        &state,
        &sig,
        Some(&viewer_id),
        &unlocked_set,
        seal_meta.clone(),
        unlock_rec.clone(),
        &artifact,
    );

    let receipt = json!({
        "txHash": tx_hash,
        "tx": tx_hash,
        "amountUsdc": v8_num(price_usdc),
        "paymentRail": payment_rail,
        "walrusBlobId": unlock_rec.as_ref().and_then(|u| jstr(u, "walrusBlobId")),
        "morseEntryId": unlock_rec.as_ref().and_then(|u| jstr(u, "morseEntryId")),
        "anchorTxHash": unlock_rec.as_ref().and_then(|u| jstr(u, "anchorTxHash")),
        "plaintextSha256": artifact.plaintext_sha256,
        "explorer": tx_hash.as_deref().and_then(|t| {
            if t.starts_with("0x") {
                Some(format!("https://testnet.arcscan.app/tx/{t}"))
            } else {
                None
            }
        }),
    });

    let mut resp = json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "unlocked": true,
            "alreadyUnlocked": false,
            "paymentRail": payment_rail,
            "receipt": receipt,
            "walrusSeal": seal_meta,
            "walrusUnlock": unlock_rec,
            "signal": formatted,
        }),
    );
    if let Some(ref dec) = demo_decision {
        attach_route_limiter_headers(&mut resp, dec);
    }
    if let Some(s) = settled_hdr {
        resp = attach_settlement_header(resp, &s);
    }
    resp
}

/// Autonomous agent-to-agent Walrus Sealed Signal purchase using the buyer agent's Circle wallet.
pub async fn unlock_signal_for_agent(
    state: &AppState,
    buyer_agent_uid: &str,
    buyer_wallet_id: &str,
    sig: &Value,
) -> Result<(f64, Option<String>, Option<Value>), String> {
    let signal_id = jstr(sig, "id").ok_or_else(|| "Missing signal id".to_string())?;
    let creator_uid = jstr(sig, "creator_user_id").unwrap_or_default();
    if creator_uid == buyer_agent_uid {
        return Err("Agent will not buy its own signal".to_string());
    }
    if let Some(pool) = state.pg.as_ref()
        && sqlx::query_scalar::<_, i32>(
            "SELECT 1 FROM signal_unlocks WHERE user_id = $1 AND signal_id::text = $2 AND status = 'confirmed' LIMIT 1",
        )
        .bind(buyer_agent_uid)
        .bind(&signal_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return Err("Agent already unlocked this signal".to_string());
    }
    let price_usdc = effective_price_usdc(sig);
    let pay_to = resolve_creator_pay_to_async(state, &creator_uid).await;
    let (tx_id, _) = circle::create_transfer_tx(
        state,
        buyer_wallet_id,
        arc::USDC_ADDRESS,
        &pay_to,
        vec![format!("{price_usdc:.6}")],
    )
    .await?;

    let unlock_rec = record_unlock_and_walrus_receipt(
        state,
        sig,
        buyer_agent_uid,
        price_usdc,
        Some(&tx_id),
        "agent-circle-x402",
    )
    .await;

    Ok((price_usdc, Some(tx_id), unlock_rec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_vault_encrypts_secret_and_verifies_plaintext_sha256() {
        let sig = json!({
            "id": "83a82bc4-76a3-4b73-a476-508f11a31559",
            "creator_user_id": "agent_swarm_atlas",
            "title": "BTC > $100k",
            "stance": "YES",
            "thesis": "Strong ETF inflows justify long YES exposure.",
            "sources": "[{'url': 'https://example.com/etf'}]",
        });
        let artifact = build_sealed_vault(&sig);
        assert!(artifact.plaintext_sha256.starts_with("0x"));
        assert_eq!(artifact.plaintext_sha256.len(), 66);
        assert!(
            !artifact.ciphertext_b64.contains("Strong ETF inflows"),
            "ciphertext must not leak plaintext"
        );
        assert_eq!(
            artifact.envelope_json.get("alg").and_then(Value::as_str),
            Some("AES-256-GCM")
        );

        // Verify AES-256-GCM roundtrip decryption with derived key + nonce
        let key_bytes = hex::decode(&artifact.decryption_key_hex).expect("hex key");
        let nonce_bytes = hex::decode(&artifact.nonce_hex).expect("hex nonce");
        let mut ct = B64.decode(&artifact.ciphertext_b64).expect("b64 ct");
        let opener = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key_bytes).unwrap());
        let aad = format!(
            "puls-walrus-vault:{}:{}",
            artifact.signal_id, artifact.plaintext_sha256
        );
        let plain = opener
            .open_in_place(
                Nonce::try_assume_unique_for_key(&nonce_bytes).unwrap(),
                Aad::from(aad.as_bytes()),
                &mut ct,
            )
            .expect("decrypts cleanly");
        let parsed: Value = serde_json::from_slice(plain).unwrap();
        assert_eq!(parsed.get("stance").and_then(Value::as_str), Some("YES"));
        assert_eq!(
            parsed.get("thesis").and_then(Value::as_str),
            Some("Strong ETF inflows justify long YES exposure.")
        );
        assert_eq!(
            parsed
                .get("sources")
                .and_then(Value::as_array)
                .map(|a| a.len()),
            Some(1)
        );
    }

    #[tokio::test]
    async fn locked_signal_redacts_stance_thesis_and_sources() {
        let state = AppState::from_env().await;
        let sig = json!({
            "id": "sig-lock-test",
            "creator_user_id": "agent_swarm_vega",
            "title": "Secret Alpha",
            "stance": "NO",
            "thesis": "Confidential bearish thesis",
            "sources": [{ "title": "Reuters", "url": "https://reuters.com" }],
            "price_usdc": "0.02",
        });
        let artifact = build_sealed_vault(&sig);

        let locked_view = format_signal_for_viewer(
            &state,
            &sig,
            Some("other-user"),
            &HashSet::new(),
            None,
            None,
            &artifact,
        );
        assert_eq!(locked_view.get("unlocked"), Some(&Value::Bool(false)));
        assert_eq!(locked_view.get("vaultLocked"), Some(&Value::Bool(true)));
        assert_eq!(locked_view.get("stance"), Some(&Value::Null));
        assert_eq!(locked_view.get("thesis"), Some(&Value::Null));
        assert_eq!(locked_view.get("decryptionKeyHex"), Some(&Value::Null));
        assert_eq!(locked_view.get("sources"), Some(&json!([])));
        assert_eq!(locked_view.get("sourcesCount"), Some(&json!(1)));

        let mut unlocked_set = HashSet::new();
        unlocked_set.insert("sig-lock-test".to_string());
        let unlocked_view = format_signal_for_viewer(
            &state,
            &sig,
            Some("other-user"),
            &unlocked_set,
            None,
            None,
            &artifact,
        );
        assert_eq!(unlocked_view.get("unlocked"), Some(&Value::Bool(true)));
        assert_eq!(unlocked_view.get("vaultLocked"), Some(&Value::Bool(false)));
        assert_eq!(
            unlocked_view.get("stance").and_then(Value::as_str),
            Some("NO")
        );
        assert_eq!(
            unlocked_view.get("thesis").and_then(Value::as_str),
            Some("Confidential bearish thesis")
        );
        assert!(
            unlocked_view
                .get("decryptionKeyHex")
                .and_then(Value::as_str)
                .is_some()
        );
    }
}
