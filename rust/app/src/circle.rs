use std::time::Duration;

use axum::http::HeaderMap;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ring::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use rsa::pkcs8::DecodePublicKey;
use rsa::{Oaep, RsaPublicKey};
use serde_json::{Value, json};
use sha2::Sha256;
use tracing::{info, warn};
use uuid::Uuid;

use crate::arc;
use crate::state::{AppState, events};

const CIRCLE_BASE: &str = "https://api.circle.com";
const CIRCLE_QUEUE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct WalletInfo {
    pub wallet_id: String,
    pub address: String,
    pub usdc_balance: String,
    pub exact_usdc_balance: String,
}

impl WalletInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "walletId": self.wallet_id,
            "address": self.address,
            "usdcBalance": self.usdc_balance,
            "exactUsdcBalance": self.exact_usdc_balance,
        })
    }
}

pub fn api_key() -> Option<String> {
    std::env::var("CIRCLE_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn entity_secret() -> Option<String> {
    std::env::var("CIRCLE_ENTITY_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn is_configured() -> bool {
    api_key().is_some() && entity_secret().is_some()
}

/// Encrypt the 32-byte hex `CIRCLE_ENTITY_SECRET` with Circle's RSA SPKI public key (RSA-OAEP SHA-256).
pub fn encrypt_entity_secret_with_pem(secret_hex: &str, pem: &str) -> Result<String, String> {
    let clean_hex = secret_hex
        .trim()
        .strip_prefix("0x")
        .unwrap_or(secret_hex.trim());
    let secret_bytes =
        hex::decode(clean_hex).map_err(|e| format!("Invalid CIRCLE_ENTITY_SECRET hex: {e}"))?;
    if secret_bytes.len() != 32 {
        return Err(format!(
            "CIRCLE_ENTITY_SECRET must be 32 bytes (64 hex chars), got {} bytes",
            secret_bytes.len()
        ));
    }
    let pub_key = RsaPublicKey::from_public_key_pem(pem)
        .map_err(|e| format!("Invalid Circle RSA public key PEM: {e}"))?;
    let mut rng = rand::thread_rng();
    let encrypted = pub_key
        .encrypt(&mut rng, Oaep::new::<Sha256>(), &secret_bytes)
        .map_err(|e| format!("RSA-OAEP encrypt failed: {e}"))?;
    Ok(B64.encode(encrypted))
}

async fn get_entity_public_key_pem(state: &AppState) -> Result<String, String> {
    if let Some(cached) = state
        .circle_public_key
        .read()
        .expect("circle pubkey rwlock poisoned")
        .clone()
    {
        return Ok(cached);
    }

    let key = api_key().ok_or_else(|| "CIRCLE_API_KEY not set".to_string())?;
    let resp = state
        .http
        .get(format!("{CIRCLE_BASE}/v1/w3s/config/entity/publicKey"))
        .bearer_auth(&key)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Circle publicKey request failed: {e}"))?;

    if !resp.status().is_success() {
        let txt = resp.text().await.unwrap_or_default();
        return Err(format!("Circle publicKey HTTP error: {txt}"));
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|e| format!("Circle publicKey JSON parse error: {e}"))?;
    let pem = data
        .pointer("/data/publicKey")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Missing data.publicKey in Circle response".to_string())?;

    *state
        .circle_public_key
        .write()
        .expect("circle pubkey rwlock poisoned") = Some(pem.clone());
    Ok(pem)
}

async fn fresh_ciphertext(state: &AppState) -> Result<String, String> {
    let secret = entity_secret().ok_or_else(|| "CIRCLE_ENTITY_SECRET not set".to_string())?;
    let pem = get_entity_public_key_pem(state).await?;
    encrypt_entity_secret_with_pem(&secret, &pem)
}

async fn circle_get(state: &AppState, path: &str) -> Result<Value, String> {
    if state.circle_breaker.is_open() {
        return Err("Circle circuit breaker open (cooldown)".to_string());
    }
    let key = api_key().ok_or_else(|| "CIRCLE_API_KEY not set".to_string())?;

    let _permit = tokio::time::timeout(CIRCLE_QUEUE_TIMEOUT, state.circle_semaphore.acquire())
        .await
        .map_err(|_| "Circle queue timeout — too many concurrent calls".to_string())?
        .map_err(|_| "Circle semaphore closed".to_string())?;

    let res = state
        .http
        .get(format!("{CIRCLE_BASE}{path}"))
        .bearer_auth(&key)
        .header("Accept", "application/json")
        .send()
        .await;

    match res {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                state.circle_breaker.record();
                return Err(format!("Circle GET {path} ({status}): {text}"));
            }
            state.circle_breaker.reset();
            serde_json::from_str(&text).map_err(|e| format!("Circle GET {path} JSON error: {e}"))
        }
        Err(e) => {
            state.circle_breaker.record();
            Err(format!("Circle GET {path} failed: {e}"))
        }
    }
}

async fn circle_post(state: &AppState, path: &str, mut payload: Value) -> Result<Value, String> {
    if state.circle_breaker.is_open() {
        return Err("Circle circuit breaker open (cooldown)".to_string());
    }
    let key = api_key().ok_or_else(|| "CIRCLE_API_KEY not set".to_string())?;
    let ciphertext = fresh_ciphertext(state).await?;
    if let Some(obj) = payload.as_object_mut() {
        obj.entry("idempotencyKey")
            .or_insert_with(|| Value::String(Uuid::new_v4().to_string()));
        obj.insert(
            "entitySecretCiphertext".to_string(),
            Value::String(ciphertext),
        );
    }

    let _permit = tokio::time::timeout(CIRCLE_QUEUE_TIMEOUT, state.circle_semaphore.acquire())
        .await
        .map_err(|_| "Circle queue timeout — too many concurrent calls".to_string())?
        .map_err(|_| "Circle semaphore closed".to_string())?;

    let res = state
        .http
        .post(format!("{CIRCLE_BASE}{path}"))
        .bearer_auth(&key)
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await;

    match res {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                state.circle_breaker.record();
                return Err(format!("Circle POST {path} ({status}): {text}"));
            }
            state.circle_breaker.reset();
            serde_json::from_str(&text).map_err(|e| format!("Circle POST {path} JSON error: {e}"))
        }
        Err(e) => {
            state.circle_breaker.record();
            Err(format!("Circle POST {path} failed: {e}"))
        }
    }
}

pub async fn ensure_wallet_set(state: &AppState) -> Result<String, String> {
    if let Some(existing) = state
        .circle_wallet_set_id
        .read()
        .expect("wallet_set_id rwlock poisoned")
        .clone()
    {
        return Ok(existing);
    }

    let res = circle_post(
        state,
        "/v1/w3s/developer/walletSets",
        json!({ "name": "Puls Users" }),
    )
    .await?;
    let id = res
        .pointer("/data/walletSet/id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Missing walletSet.id from Circle".to_string())?;

    *state
        .circle_wallet_set_id
        .write()
        .expect("wallet_set_id rwlock poisoned") = Some(id.clone());
    info!("[circle] Created wallet set: {id}");
    Ok(id)
}

pub async fn create_arc_wallet(
    state: &AppState,
    wallet_set_id: &str,
) -> Result<(String, String), String> {
    let res = circle_post(
        state,
        "/v1/w3s/developer/wallets",
        json!({
            "accountType": state.wallet_account_type,
            "blockchains": ["ARC-TESTNET"],
            "count": 1,
            "walletSetId": wallet_set_id,
        }),
    )
    .await?;
    let wallet = res
        .pointer("/data/wallets/0")
        .ok_or_else(|| "Missing wallet in Circle response".to_string())?;
    let id = wallet
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Missing created wallet id".to_string())?;
    let addr = wallet
        .get("address")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((id, addr))
}

pub async fn create_contract_execution_tx(
    state: &AppState,
    wallet_id: &str,
    contract_address: &str,
    abi_sig: &str,
    abi_params: Vec<Value>,
) -> Result<(String, String), String> {
    let res = circle_post(
        state,
        "/v1/w3s/developer/transactions/contractExecution",
        json!({
            "walletId": wallet_id,
            "contractAddress": contract_address,
            "abiFunctionSignature": abi_sig,
            "abiParameters": abi_params,
            "feeLevel": "HIGH",
        }),
    )
    .await?;

    let id = res
        .pointer("/data/id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Missing tx id in Circle contractExecution response".to_string())?;
    let tx_state = res
        .pointer("/data/state")
        .and_then(Value::as_str)
        .unwrap_or("INITIATED")
        .to_string();
    Ok((id, tx_state))
}

pub async fn create_transfer_tx(
    state: &AppState,
    wallet_id: &str,
    token_address: &str,
    destination: &str,
    amounts: Vec<String>,
) -> Result<(String, String), String> {
    let res = circle_post(
        state,
        "/v1/w3s/developer/transactions/transfer",
        json!({
            "walletId": wallet_id,
            "tokenAddress": token_address,
            "blockchain": "ARC-TESTNET",
            "destinationAddress": destination,
            "amounts": amounts,
            "feeLevel": "HIGH",
        }),
    )
    .await?;

    let id = res
        .pointer("/data/id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Missing tx id in Circle transfer response".to_string())?;
    let tx_state = res
        .pointer("/data/state")
        .and_then(Value::as_str)
        .unwrap_or("INITIATED")
        .to_string();
    Ok((id, tx_state))
}

pub async fn get_transaction(state: &AppState, tx_id: &str) -> Result<Value, String> {
    circle_get(state, &format!("/v1/w3s/transactions/{tx_id}")).await
}

pub async fn get_wallet_id(state: &AppState, user_id: &str) -> Option<String> {
    if let Some(w) = state.puls_cache.wallet_by_user(user_id)
        && let Some(id) = w.get("wallet_id").and_then(Value::as_str)
        && !id.is_empty()
    {
        return Some(id.to_string());
    }
    let pool = state.pg.as_ref()?;
    sqlx::query_scalar::<_, String>("SELECT wallet_id FROM wallets WHERE user_id = $1 LIMIT 1")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

pub async fn save_wallet(state: &AppState, user_id: &str, wallet_id: &str, address: Option<&str>) {
    if let Some(addr) = address.filter(|a| !a.is_empty()) {
        state
            .wallet_addr_cache
            .set(wallet_id.to_string(), Value::String(addr.to_string()))
            .await;
    }
    if let Some(pool) = state.pg.as_ref() {
        let res = sqlx::query(
            "INSERT INTO wallets (user_id, wallet_id) VALUES ($1, $2) \
             ON CONFLICT (user_id) DO UPDATE SET wallet_id = EXCLUDED.wallet_id",
        )
        .bind(user_id)
        .bind(wallet_id)
        .execute(pool)
        .await;
        if let Err(e) = res {
            warn!("[saveWallet] upsert failed for {user_id}: {e}");
        }
    }

    state.emit_event(
        events::WALLET_CREATED,
        json!({
            "user_id": user_id,
            "wallet_id": wallet_id,
            "address": address.unwrap_or(""),
            "last_balance": "0",
        }),
    );
}

pub async fn get_wallet_info(state: &AppState, wallet_id: &str) -> WalletInfo {
    let mut address = state
        .wallet_addr_cache
        .get(wallet_id)
        .await
        .and_then(|v| v.as_str().map(str::to_string));

    if address.is_none() {
        match circle_get(state, &format!("/v1/w3s/wallets/{wallet_id}")).await {
            Ok(wres) => {
                if let Some(addr) = wres
                    .pointer("/data/wallet/address")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|s| !s.is_empty())
                {
                    state
                        .wallet_addr_cache
                        .set(wallet_id.to_string(), Value::String(addr.clone()))
                        .await;
                    address = Some(addr);
                }
            }
            Err(e) => {
                warn!("[getWalletInfo] Circle lookup failed for {wallet_id}: {e}");
            }
        }
    }

    let Some(addr) = address.filter(|a| !a.is_empty()) else {
        return WalletInfo {
            wallet_id: wallet_id.to_string(),
            address: String::new(),
            usdc_balance: "0.00".to_string(),
            exact_usdc_balance: "0".to_string(),
        };
    };

    if let Some(cached) = state.balance_cache.get(&addr).await
        && let (Some(bal), Some(exact)) = (
            cached.get("balance").and_then(Value::as_str),
            cached.get("exact").and_then(Value::as_str),
        )
    {
        return WalletInfo {
            wallet_id: wallet_id.to_string(),
            address: addr,
            usdc_balance: bal.to_string(),
            exact_usdc_balance: exact.to_string(),
        };
    }

    let mut exact = "0".to_string();
    let mut balance = "0.00".to_string();
    let mut verified_balance = false;

    match arc::get_usdc_balance_micro(state, &addr).await {
        Ok(raw) => {
            let val = (raw as f64) / 1_000_000.0;
            exact = val.to_string();
            balance = format!("{val:.2}");
            verified_balance = true;
        }
        Err(_) => {
            if let Ok(bres) =
                circle_get(state, &format!("/v1/w3s/wallets/{wallet_id}/balances")).await
                && let Some(items) = bres
                    .pointer("/data/tokenBalances")
                    .and_then(Value::as_array)
            {
                let chosen = items
                    .iter()
                    .find(|item| {
                        item.pointer("/token/tokenAddress")
                            .and_then(Value::as_str)
                            .is_some_and(|a| a.eq_ignore_ascii_case(arc::USDC_ADDRESS))
                    })
                    .or_else(|| {
                        items.iter().find(|item| {
                            item.pointer("/token/symbol")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.eq_ignore_ascii_case("USDC"))
                        })
                    });
                if let Some(item) = chosen
                    && let Some(amt_str) = item.get("amount").and_then(Value::as_str)
                {
                    exact = amt_str.to_string();
                    let num = amt_str.parse::<f64>().unwrap_or(0.0);
                    balance = format!("{num:.2}");
                    verified_balance = true;
                }
            }
        }
    }

    if verified_balance {
        state
            .balance_cache
            .set(addr.clone(), json!({ "balance": balance, "exact": exact }))
            .await;
    }

    WalletInfo {
        wallet_id: wallet_id.to_string(),
        address: addr,
        usdc_balance: balance,
        exact_usdc_balance: exact,
    }
}

/// Extract the raw 65-byte uncompressed P-256 point (`0x04 || X || Y`) from an X.509 SPKI DER public key.
pub fn extract_p256_uncompressed_point(spki_der: &[u8]) -> Option<&[u8]> {
    if spki_der.len() < 65 {
        return None;
    }
    let tail = &spki_der[spki_der.len() - 65..];
    if tail[0] == 0x04 { Some(tail) } else { None }
}

pub fn verify_p256_der_signature(spki_der: &[u8], raw_body: &[u8], sig_der: &[u8]) -> bool {
    let Some(point) = extract_p256_uncompressed_point(spki_der) else {
        return false;
    };
    let pub_key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point);
    pub_key.verify(raw_body, sig_der).is_ok()
}

/// Verify Circle webhook ECDSA P-256 SHA-256 signature (`X-Circle-Signature` + `X-Circle-Key-Id`).
/// Returns `Some(true)` if verified, `Some(false)` if forged, `None` if headers or key fetch unavailable.
pub async fn verify_webhook_signature(
    state: &AppState,
    headers: &HeaderMap,
    raw_body: &[u8],
) -> Option<bool> {
    let sig_b64 = headers.get("x-circle-signature")?.to_str().ok()?.trim();
    let key_id = headers.get("x-circle-key-id")?.to_str().ok()?.trim();
    if sig_b64.is_empty() || key_id.is_empty() {
        return None;
    }

    let sig_der = match B64.decode(sig_b64) {
        Ok(b) => b,
        Err(_) => return Some(false),
    };

    let cached_der = {
        let g = state
            .circle_webhook_keys
            .read()
            .expect("webhook keys rwlock poisoned");
        g.get(key_id).cloned()
    };

    let spki_der = if let Some(der) = cached_der {
        der
    } else {
        let key = api_key()?;
        let urls = [
            format!("{CIRCLE_BASE}/v2/notifications/publicKey/{key_id}"),
            format!("{CIRCLE_BASE}/v2/cpn/notifications/publicKey/{key_id}"),
        ];
        let mut found = None;
        for url in urls {
            if let Ok(resp) = state
                .http
                .get(&url)
                .bearer_auth(&key)
                .header("Accept", "application/json")
                .send()
                .await
                && resp.status().is_success()
                && let Ok(j) = resp.json::<Value>().await
                && let Some(b64) = j.pointer("/data/publicKey").and_then(Value::as_str)
                && let Ok(der) = B64.decode(b64)
            {
                found = Some(der);
                break;
            }
        }
        let der = found?;
        let mut g = state
            .circle_webhook_keys
            .write()
            .expect("webhook keys rwlock poisoned");
        g.insert(key_id.to_string(), der.clone());
        der
    };

    Some(verify_p256_der_signature(&spki_der, raw_body, &sig_der))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rsa::RsaPrivateKey;
    use rsa::pkcs8::EncodePublicKey;

    #[test]
    fn rsa_oaep_entity_secret_roundtrip() {
        let mut rng = rand::thread_rng();
        let priv_key = RsaPrivateKey::new(&mut rng, 2048).expect("keygen");
        let pub_pem = priv_key
            .to_public_key()
            .to_public_key_pem(rsa::pkcs8::LineEnding::LF)
            .expect("pem");

        let secret_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let ct_b64 =
            encrypt_entity_secret_with_pem(secret_hex, &pub_pem).expect("encrypt ciphertext");
        let ct = B64.decode(ct_b64).expect("decode b64");
        let dec = priv_key
            .decrypt(Oaep::new::<Sha256>(), &ct)
            .expect("decrypt ciphertext");
        assert_eq!(hex::encode(dec), secret_hex);
    }

    #[test]
    fn rsa_oaep_rejects_short_secret() {
        assert!(encrypt_entity_secret_with_pem("abcd", "not-a-pem").is_err());
    }

    #[test]
    fn p256_webhook_signature_verification() {
        let rng = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).expect("pkcs8");
        let key_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
                .expect("key pair");

        // Build SPKI header prefix (26 bytes for P-256) + 65-byte uncompressed public key point
        let mut spki_der = vec![
            0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
            0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
        ];
        spki_der.extend_from_slice(key_pair.public_key().as_ref());

        let msg = br#"{"notificationId":"n1","notificationType":"transactions.outbound"}"#;
        let sig = key_pair.sign(&rng, msg).expect("sign");

        assert!(verify_p256_der_signature(&spki_der, msg, sig.as_ref()));
        assert!(!verify_p256_der_signature(
            &spki_der,
            br#"{"tampered":true}"#,
            sig.as_ref()
        ));
    }
}
