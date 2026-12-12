use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use argon2::{Algorithm, Argon2, Params, Version};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::{info, warn};

const DEFAULT_FAUCET_URL: &str = "https://faucet.testnet.sui.io";
const DEFAULT_GRAPHQL_URL: &str = "https://graphql.testnet.sui.io/graphql";
const DEFAULT_SUI_GRPC_URL: &str = "https://fullnode.testnet.sui.io:443";
const DEFAULT_WALLET_ADDRESS: &str =
    "0x29942f2e9ace38f52d24923402a89ff22ebcd107e818b5a25327cb62830f91ec";

const SUI_COIN_TYPE: &str =
    "0x0000000000000000000000000000000000000000000000000000000000000002::sui::SUI";
const WAL_COIN_TYPE: &str =
    "0x8270feb7375eee355e64fdb69c50abb6b5f9393a722883c1cf45f8e26048810a::wal::WAL";

const WAL_EXCHANGE_PACKAGE: &str =
    "0x82593828ed3fcb8c6a235eac9abd0adbe9c5f9bbffa9b1e7a45cdd884481ef9f";
const TESTNET_EXCHANGE_IDS: &[&str] = &[
    "0xf4d164ea2def5fe07dc573992a029e010dba09b1a8dcbc44c5c2e79567f39073",
    "0x19825121c52080bb1073662231cfea5c0e4d905fd13e95f21e9a018f2ef41862",
    "0x83b454e524c71f30803f4d6c302a86fb6a39e96cdfb873c2d1e93bc1c26a3bc5",
    "0x8d63209cf8589ce7aef8f262437163c67577ed09f3e636a9d8e0813843fb8bf1",
];

const DEFAULT_SUI_MIN_MIST: u128 = 500_000_000; // 0.5 SUI
const DEFAULT_WAL_MIN_MIST: u128 = 500_000_000; // 0.5 WAL
const DEFAULT_WAL_SWAP_MIST: u128 = 500_000_000; // 0.5 SUI -> ~0.5 WAL
const SUI_GAS_RESERVE_MIST: u128 = 400_000_000; // Keep at least 0.4 SUI for gas

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaucetChallenge {
    pub version: u32,
    pub domain: String,
    pub algorithm: String,
    pub argon2_version: u32,
    pub memory_size: u32,
    pub iterations: u32,
    pub parallelism: u32,
    pub hash_length: usize,
    pub salt: String,
    pub chain_id: String,
    pub checkpoint_seq: String,
    pub checkpoint_digest: String,
    #[serde(default)]
    pub random_bytes: String,
    pub faucet_address: String,
    pub recipient: String,
    pub threshold: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub window_seconds: Option<u64>,
    #[serde(default)]
    #[allow(dead_code)]
    pub amount_mist: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GasSubmitPayload {
    pub recipient: String,
    pub checkpoint_seq: String,
    pub nonce: String,
    pub hash_hex: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FaucetErrorBody {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    preimage_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SuiWalBalances {
    pub sui_mist: u128,
    pub wal_mist: u128,
}

fn ensure_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn env_u128(key: &str, default: u128) -> u128 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u128>().ok())
        .unwrap_or(default)
}

pub fn auto_faucet_enabled() -> bool {
    if let Ok(v) = std::env::var("SUI_FAUCET_ENABLED") {
        let low = v.trim().to_ascii_lowercase();
        return matches!(low.as_str(), "1" | "true" | "yes" | "on");
    }
    let network = std::env::var("MORSE_NETWORK")
        .unwrap_or_else(|_| "testnet".to_string())
        .trim()
        .to_ascii_lowercase();
    network == "testnet"
}

pub fn target_wallet_address() -> String {
    std::env::var("SUI_WALLET_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| normalize_sui_address(&s))
        .unwrap_or_else(|| DEFAULT_WALLET_ADDRESS.to_string())
}

/// Normalize a Sui address to `0x` + 64 lowercase hex characters (zero-padded on the left).
pub fn normalize_sui_address(addr: &str) -> String {
    let trimmed = addr.trim().strip_prefix("0x").or_else(|| addr.trim().strip_prefix("0X")).unwrap_or(addr.trim());
    let lower = trimmed.to_ascii_lowercase();
    if lower.len() >= 64 {
        format!("0x{lower}")
    } else {
        format!("0x{:0>64}", lower)
    }
}

/// Build the 8-line preimage per Sui Faucet PoW v1 spec (section 2).
pub fn build_pow_preimage(
    domain: &str,
    chain_id: &str,
    checkpoint_seq: &str,
    checkpoint_digest: &str,
    random_bytes: &str,
    faucet_address: &str,
    recipient: &str,
    nonce: u64,
) -> String {
    let faucet_norm = normalize_sui_address(faucet_address);
    let recipient_norm = normalize_sui_address(recipient);
    format!(
        "{domain}\n{chain_id}\n{checkpoint_seq}\n{checkpoint_digest}\n{random_bytes}\n{faucet_norm}\n{recipient_norm}\n{nonce}"
    )
}

#[cfg(test)]
pub fn argon2d_pow_hash(preimage: &str, salt: &str) -> Result<[u8; 32], String> {
    let params = Params::new(8192, 1, 1, Some(32))
        .map_err(|e| format!("Invalid Argon2d params: {e}"))?;
    let argon2 = Argon2::new(Algorithm::Argon2d, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon2
        .hash_password_into(preimage.as_bytes(), salt.as_bytes(), &mut out)
        .map_err(|e| format!("Argon2d hash error: {e}"))?;
    Ok(out)
}

pub fn hash_first_u64_be(hash: &[u8; 32]) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&hash[..8]);
    u64::from_be_bytes(bytes)
}

pub fn validate_challenge(ch: &FaucetChallenge) -> Result<u64, String> {
    if ch.version != 1 {
        return Err(format!("Unsupported faucet PoW version: {}", ch.version));
    }
    if ch.domain != "sui-faucet-pow/1" {
        return Err(format!("Unexpected PoW domain: {}", ch.domain));
    }
    if !ch.algorithm.eq_ignore_ascii_case("argon2d") || ch.argon2_version != 19 {
        return Err(format!(
            "Unsupported Argon2 variant: {} v{}",
            ch.algorithm, ch.argon2_version
        ));
    }
    if ch.memory_size != 8192 || ch.iterations != 1 || ch.parallelism != 1 || ch.hash_length != 32 {
        return Err(format!(
            "Unexpected Argon2 parameters: m={} t={} p={} len={}",
            ch.memory_size, ch.iterations, ch.parallelism, ch.hash_length
        ));
    }
    if ch.salt != "sui-faucet-pow-1" {
        return Err(format!("Unexpected salt: {}", ch.salt));
    }
    ch.threshold
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("Invalid threshold '{}': {e}", ch.threshold))
}

/// Grind a PoW solution on blocking worker threads.
pub fn solve_pow_blocking(ch: &FaucetChallenge) -> Result<(u64, String), String> {
    let threshold = validate_challenge(ch)?;
    let faucet_norm = normalize_sui_address(&ch.faucet_address);
    let recipient_norm = normalize_sui_address(&ch.recipient);
    let prefix = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        ch.domain,
        ch.chain_id,
        ch.checkpoint_seq,
        ch.checkpoint_digest,
        ch.random_bytes,
        faucet_norm,
        recipient_norm
    );
    let salt = ch.salt.clone();

    let expected_attempts = u64::MAX / threshold.max(1);
    let max_attempts_total: u64 = expected_attempts.saturating_mul(20).clamp(250_000, 2_000_000);
    let window_secs = ch.window_seconds.unwrap_or(60).saturating_sub(5).max(15);
    let deadline = std::time::Instant::now() + Duration::from_secs(window_secs);

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2);
    let found = AtomicBool::new(false);
    let result_slot: std::sync::Mutex<Option<(u64, String)>> = std::sync::Mutex::new(None);

    std::thread::scope(|s| {
        for tid in 0..threads {
            let prefix_ref = &prefix;
            let salt_ref = &salt;
            let found_ref = &found;
            let slot_ref = &result_slot;
            s.spawn(move || {
                let params = match Params::new(8192, 1, 1, Some(32)) {
                    Ok(p) => p,
                    Err(_) => return,
                };
                let argon2 = Argon2::new(Algorithm::Argon2d, Version::V0x13, params);
                let mut nonce = tid as u64;
                let step = threads as u64;
                let mut buf = String::with_capacity(prefix_ref.len() + 24);
                let mut out = [0u8; 32];
                let mut iters: u64 = 0;

                while nonce < max_attempts_total && !found_ref.load(Ordering::Relaxed) {
                    if iters.is_multiple_of(64) && std::time::Instant::now() >= deadline {
                        break;
                    }
                    iters += 1;
                    buf.clear();
                    buf.push_str(prefix_ref);
                    use std::fmt::Write;
                    let _ = write!(&mut buf, "{nonce}");

                    if argon2
                        .hash_password_into(buf.as_bytes(), salt_ref.as_bytes(), &mut out)
                        .is_ok()
                    {
                        let v = hash_first_u64_be(&out);
                        if v < threshold {
                            if !found_ref.swap(true, Ordering::SeqCst)
                                && let Ok(mut guard) = slot_ref.lock()
                            {
                                *guard = Some((nonce, hex::encode(out)));
                            }
                            return;
                        }
                    }
                    nonce = nonce.saturating_add(step);
                }
            });
        }
    });

    result_slot
        .into_inner()
        .ok()
        .flatten()
        .ok_or_else(|| "PoW solver exhausted max attempts or window without finding solution".to_string())
}

pub async fn query_balances(
    http: &http_reqwest::Client,
    address: &str,
) -> Result<SuiWalBalances, String> {
    let graphql_url =
        std::env::var("SUI_GRAPHQL_URL").unwrap_or_else(|_| DEFAULT_GRAPHQL_URL.to_string());
    let query = r#"
        query($addr: SuiAddress!) {
          address(address: $addr) {
            balances {
              nodes {
                coinType { repr }
                totalBalance
              }
            }
          }
        }
    "#;

    let resp = http
        .post(&graphql_url)
        .json(&json!({
            "query": query,
            "variables": { "addr": normalize_sui_address(address) }
        }))
        .send()
        .await
        .map_err(|e| format!("Sui GraphQL request failed: {e}"))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("Sui GraphQL HTTP {status}: {text}"));
    }

    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Sui GraphQL JSON: {e}"))?;

    if let Some(errs) = body.get("errors") {
        return Err(format!("Sui GraphQL errors: {errs}"));
    }

    let mut out = SuiWalBalances::default();
    if let Some(nodes) = body
        .pointer("/data/address/balances/nodes")
        .and_then(Value::as_array)
    {
        for node in nodes {
            let coin_type = node
                .pointer("/coinType/repr")
                .and_then(Value::as_str)
                .unwrap_or("");
            let bal = node
                .get("totalBalance")
                .and_then(|v| {
                    v.as_str()
                        .and_then(|s| s.parse::<u128>().ok())
                        .or_else(|| v.as_u64().map(u128::from))
                })
                .unwrap_or(0);
            if coin_type == SUI_COIN_TYPE || coin_type.ends_with("::sui::SUI") {
                out.sui_mist = bal;
            } else if coin_type == WAL_COIN_TYPE || coin_type.ends_with("::wal::WAL") {
                out.wal_mist = bal;
            }
        }
    }
    Ok(out)
}

pub async fn request_faucet_sui(http: &http_reqwest::Client, recipient: &str) -> Result<String, String> {
    let faucet_url = std::env::var("SUI_FAUCET_URL")
        .unwrap_or_else(|_| DEFAULT_FAUCET_URL.to_string())
        .trim_end_matches('/')
        .to_string();
    let recipient_norm = normalize_sui_address(recipient);

    for attempt in 0..3 {
        let challenge_url = format!("{faucet_url}/v3/challenge?recipient={recipient_norm}");
        let ch_resp = http
            .get(&challenge_url)
            .send()
            .await
            .map_err(|e| format!("Faucet challenge GET failed: {e}"))?;

        if !ch_resp.status().is_success() {
            let status = ch_resp.status();
            let text = ch_resp.text().await.unwrap_or_default();
            if matches!(status.as_u16(), 429 | 502 | 503 | 504) && attempt < 2 {
                warn!("[sui_faucet] challenge GET HTTP {status} on attempt {}; backing off 5s", attempt + 1);
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            return Err(format!("Faucet challenge HTTP {status}: {text}"));
        }

        let challenge: FaucetChallenge = ch_resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse faucet challenge JSON: {e}"))?;

        let ch_clone = challenge.clone();
        let (nonce, hash_hex) = tokio::task::spawn_blocking(move || solve_pow_blocking(&ch_clone))
            .await
            .map_err(|e| format!("PoW join error: {e}"))??;

        let payload = GasSubmitPayload {
            recipient: recipient_norm.clone(),
            checkpoint_seq: challenge.checkpoint_seq.clone(),
            nonce: nonce.to_string(),
            hash_hex,
        };

        let submit_url = format!("{faucet_url}/v3/gas");
        let gas_resp = http
            .post(&submit_url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("Faucet gas POST failed: {e}"))?;

        let status = gas_resp.status();
        let body_text = gas_resp.text().await.unwrap_or_default();
        if status.is_success() {
            let parsed: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
            let digest = parsed
                .get("digest")
                .or_else(|| parsed.pointer("/txDigest"))
                .and_then(Value::as_str)
                .unwrap_or("ok")
                .to_string();
            info!(
                "[sui_faucet] PoW faucet payout succeeded for {recipient_norm}: digest={digest} (attempt {})",
                attempt + 1
            );
            return Ok(digest);
        }

        let err_body: FaucetErrorBody = serde_json::from_str(&body_text).unwrap_or(FaucetErrorBody {
            code: None,
            error: None,
            message: Some(body_text.clone()),
            digest: None,
            preimage_sha256: None,
        });
        let code = err_body
            .code
            .as_deref()
            .or(err_body.error.as_deref())
            .unwrap_or("unknown");

        match code {
            "stale_checkpoint" => {
                warn!("[sui_faucet] stale_checkpoint on attempt {}; fetching fresh challenge", attempt + 1);
                continue;
            }
            "invalid_proof" => {
                let local_preimage = build_pow_preimage(
                    &challenge.domain,
                    &challenge.chain_id,
                    &challenge.checkpoint_seq,
                    &challenge.checkpoint_digest,
                    &challenge.random_bytes,
                    &challenge.faucet_address,
                    &recipient_norm,
                    nonce,
                );
                let local_sha = hex::encode(Sha256::digest(local_preimage.as_bytes()));
                return Err(format!(
                    "Faucet rejected proof (invalid_proof): local_sha256={local_sha}, server_sha256={:?}",
                    err_body.preimage_sha256
                ));
            }
            "overloaded" | "not_ready" => {
                warn!("[sui_faucet] faucet returned {code} on attempt {}; backing off 5s", attempt + 1);
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            "funds_unavailable" => {
                return Err("Faucet returned funds_unavailable (faucet wallet depleted)".to_string());
            }
            "already_used" => {
                if let Some(d) = err_body.digest {
                    info!("[sui_faucet] already_used with digest={d}; treating as submitted");
                    return Ok(d);
                }
                continue;
            }
            "payout_status_unknown" | "payout_failed" => {
                return Err(format!(
                    "Faucet returned {code} (digest={:?}): {:?}",
                    err_body.digest, err_body.message
                ));
            }
            _ => {
                return Err(format!("Faucet HTTP {status} ({code}): {body_text}"));
            }
        }
    }

    Err("Faucet PoW failed after 3 attempts".to_string())
}

/// Swap `amount_mist` SUI for WAL on Sui Testnet using `@mysten/sui` from morse-cli's node_modules.
pub async fn swap_sui_to_wal(amount_mist: u128) -> Result<String, String> {
    let private_key = std::env::var("MORSE_PRIVATE_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "MORSE_PRIVATE_KEY not set; cannot sign SUI->WAL swap".to_string())?;

    let grpc_url =
        std::env::var("SUI_GRPC_URL").unwrap_or_else(|_| DEFAULT_SUI_GRPC_URL.to_string());
    let exchange_ids_json = serde_json::to_string(TESTNET_EXCHANGE_IDS).unwrap_or_default();

    let script = r#"
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

function findMorseNodeModules() {
  const candidates = [
    '/usr/lib/node_modules/@arcadiasystems/morse-cli/node_modules',
    '/usr/local/lib/node_modules/@arcadiasystems/morse-cli/node_modules',
  ];
  try {
    const resolved = fs.realpathSync('/usr/bin/morse');
    candidates.unshift(path.resolve(path.dirname(resolved), '..', 'node_modules'));
  } catch (_) {}
  if (process.env.APPDATA) {
    candidates.push(path.join(process.env.APPDATA, 'npm', 'node_modules', '@arcadiasystems', 'morse-cli', 'node_modules'));
  }
  for (const dir of candidates) {
    if (fs.existsSync(path.join(dir, '@mysten', 'sui'))) return dir;
  }
  throw new Error('Could not locate @mysten/sui in morse-cli node_modules');
}

(async () => {
  const nm = findMorseNodeModules();
  const imp = (rel) => import(pathToFileURL(path.join(nm, '@mysten', 'sui', 'dist', rel)).href);
  const { SuiGrpcClient } = await imp('grpc/index.mjs');
  const { Transaction } = await imp('transactions/index.mjs');
  const { decodeSuiPrivateKey } = await imp('cryptography/index.mjs');
  const { Ed25519Keypair } = await imp('keypairs/ed25519/index.mjs');

  const rawKey = process.env.MORSE_PRIVATE_KEY;
  let keypair;
  if (rawKey.startsWith('suiprivkey')) {
    const { secretKey } = decodeSuiPrivateKey(rawKey);
    keypair = Ed25519Keypair.fromSecretKey(secretKey);
  } else {
    const clean = rawKey.replace(/^0x/, '');
    const bytes = Buffer.from(clean, clean.length >= 64 && /^[0-9a-fA-F]+$/.test(clean) ? 'hex' : 'base64');
    keypair = Ed25519Keypair.fromSecretKey(bytes.length === 33 ? bytes.subarray(1) : bytes);
  }

  const sender = keypair.toSuiAddress();
  const client = new SuiGrpcClient({ network: 'testnet', baseUrl: process.env.SUI_GRPC_URL });
  const amountMist = BigInt(process.env.SWAP_AMOUNT_MIST);
  const pkg = process.env.WAL_EXCHANGE_PACKAGE;
  const exchangeIds = JSON.parse(process.env.WAL_EXCHANGE_IDS);

  let lastErr = null;
  for (const exchId of exchangeIds) {
    try {
      const tx = new Transaction();
      tx.setSender(sender);
      const [suiCoin] = tx.splitCoins(tx.gas, [amountMist]);
      const walCoin = tx.moveCall({
        target: `${pkg}::wal_exchange::exchange_all_for_wal`,
        arguments: [tx.object(exchId), suiCoin],
      });
      tx.transferObjects([walCoin], sender);

      const res = await client.signAndExecuteTransaction({
        signer: keypair,
        transaction: tx,
      });
      if (res?.$kind === 'FailedTransaction' || res?.FailedTransaction) {
        throw new Error(`FailedTransaction: ${JSON.stringify(res.FailedTransaction || res)}`);
      }
      const txObj = res?.Transaction || res;
      const status = txObj?.effects?.status || txObj?.status;
      if (status && (status.success === false || status.status === 'failure')) {
        throw new Error(`On-chain swap failed: ${JSON.stringify(status)}`);
      }
      const digest = txObj?.digest || JSON.stringify(res);
      console.log(JSON.stringify({ ok: true, digest, exchangeId: exchId, sender }));
      process.exit(0);
    } catch (e) {
      lastErr = e;
    }
  }
  console.error(lastErr ? (lastErr.stack || lastErr.message || String(lastErr)) : 'All exchange objects failed');
  process.exit(1);
})();
"#;

    let mut cmd = tokio::process::Command::new("node");
    cmd.arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .env("MORSE_PRIVATE_KEY", private_key)
        .env("SUI_GRPC_URL", grpc_url)
        .env("SWAP_AMOUNT_MIST", amount_mist.to_string())
        .env("WAL_EXCHANGE_PACKAGE", WAL_EXCHANGE_PACKAGE)
        .env("WAL_EXCHANGE_IDS", exchange_ids_json);

    let output = timeout(Duration::from_secs(45), cmd.output())
        .await
        .map_err(|_| "Node SUI->WAL swap timed out".to_string())?
        .map_err(|e| format!("Failed to spawn node for SUI->WAL swap: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!(
            "SUI->WAL swap exited with {}: {} {}",
            output.status, stderr, stdout
        ));
    }

    let parsed: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    let digest = parsed
        .get("digest")
        .and_then(Value::as_str)
        .unwrap_or(&stdout)
        .to_string();
    info!("[sui_faucet] swapped {amount_mist} MIST SUI -> WAL (digest={digest})");
    Ok(digest)
}

/// Ensure the backend Sui wallet has enough SUI (for gas) and WAL (for Walrus proofs).
/// Automatically requests testnet SUI via PoW faucet and swaps SUI -> WAL when below thresholds.
pub async fn ensure_walrus_balances(http: &http_reqwest::Client) -> Result<SuiWalBalances, String> {
    if !auto_faucet_enabled() {
        return Err("Sui auto-faucet disabled".to_string());
    }

    let _guard = ensure_lock().lock().await;

    let addr = target_wallet_address();
    let min_sui = env_u128("SUI_MIN_BALANCE_MIST", DEFAULT_SUI_MIN_MIST);
    let min_wal = env_u128("WAL_MIN_BALANCE_MIST", DEFAULT_WAL_MIN_MIST);
    let swap_amt = env_u128("WAL_SWAP_AMOUNT_MIST", DEFAULT_WAL_SWAP_MIST);

    let mut bal = query_balances(http, &addr).await?;
    info!(
        "[sui_faucet] wallet {addr} balances: SUI={} MIST, WAL={} MIST",
        bal.sui_mist, bal.wal_mist
    );

    let need_wal_swap = bal.wal_mist < min_wal;
    let required_sui = if need_wal_swap {
        min_sui.max(swap_amt + SUI_GAS_RESERVE_MIST)
    } else {
        min_sui
    };

    if bal.sui_mist < required_sui {
        info!(
            "[sui_faucet] SUI ({} MIST) below target ({} MIST) — requesting PoW faucet",
            bal.sui_mist, required_sui
        );
        match request_faucet_sui(http, &addr).await {
            Ok(_) => {
                // Give indexer/fullnode a moment to reflect the payout
                tokio::time::sleep(Duration::from_secs(3)).await;
                if let Ok(updated) = query_balances(http, &addr).await {
                    bal = updated;
                }
            }
            Err(e) => {
                warn!("[sui_faucet] PoW faucet request failed: {e}");
                if bal.sui_mist < SUI_GAS_RESERVE_MIST {
                    return Err(e);
                }
            }
        }
    }

    if bal.wal_mist < min_wal && bal.sui_mist > SUI_GAS_RESERVE_MIST + 50_000_000 {
        let max_swappable = bal.sui_mist.saturating_sub(SUI_GAS_RESERVE_MIST);
        let actual_swap = swap_amt.min(max_swappable);
        if actual_swap >= 50_000_000 {
            match swap_sui_to_wal(actual_swap).await {
                Ok(_) => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if let Ok(updated) = query_balances(http, &addr).await {
                        bal = updated;
                    }
                    crate::morse::clear_cooldown();
                    info!(
                        "[sui_faucet] WAL topped up ({} MIST); cleared Morse cooldown",
                        bal.wal_mist
                    );
                }
                Err(e) => {
                    warn!("[sui_faucet] SUI->WAL swap failed: {e}");
                    return Err(e);
                }
            }
        }
    } else if bal.wal_mist >= min_wal && bal.sui_mist >= min_sui {
        crate::morse::clear_cooldown();
    }

    Ok(bal)
}

/// Fire-and-forget trigger called when Morse hits "Insufficient balance".
pub fn trigger_topup_now(http: http_reqwest::Client) {
    if !auto_faucet_enabled() {
        return;
    }
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let res = ensure_walrus_balances(&http).await;
        if let Err(e) = res {
            warn!("[sui_faucet] on-demand topup failed: {e}");
        }
        IN_FLIGHT.store(false, Ordering::SeqCst);
    });
}

pub fn spawn_background_faucet_keeper(http: http_reqwest::Client) {
    if !auto_faucet_enabled() {
        info!("[sui_faucet] disabled (non-testnet or SUI_FAUCET_ENABLED=false)");
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(8)).await;
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        loop {
            tick.tick().await;
            if let Err(e) = ensure_walrus_balances(&http).await {
                warn!("[sui_faucet] periodic balance check failed: {e}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_short_and_mixed_case_addresses() {
        assert_eq!(
            normalize_sui_address("0x2"),
            "0x0000000000000000000000000000000000000000000000000000000000000002"
        );
        assert_eq!(
            normalize_sui_address("0x29942F2E9ACE38F52D24923402A89FF22EBCD107E818B5A25327CB62830F91EC"),
            "0x29942f2e9ace38f52d24923402a89ff22ebcd107e818b5a25327cb62830f91ec"
        );
    }

    #[test]
    fn matches_official_sui_pow_conformance_vectors() {
        // Official vectors from https://faucet.sui.io/pow-spec/pow-vectors.json
        let domain = "sui-faucet-pow/1";
        let salt = "sui-faucet-pow-1";
        let chain_id = "8wWZfv1HjQxjB5ncmC9CQqqRqUMBiEZXnc5FhS9zRe1v";
        let seq = "1713342";
        let digest = "GzBdc9tbUe3s2PK1iVJcyQBj5TvdX7bJiAHWbhBDYiYb";
        let faucet_addr = "0x949cd75a2485cc18b8258634ffd9b849a687e2e2a0b4c2444a21f007fc79adc4";
        let recipient = "0x1111111111111111111111111111111111111111111111111111111111111111";
        let rand_present = "mJ4ZqDXQasy17GTiGfp0/OYAGCR+7reLM5+Gb39YtoAIaPuh1wj+z5J7po+eSze3";

        let cases: &[(&str, u64, &str, u64)] = &[
            (
                rand_present,
                0,
                "31f6ec0e9169705f6105219eebbbc77420f1d9273d407db5df17b4d090afb92d",
                3600324499442593887,
            ),
            (
                rand_present,
                42,
                "959c60b9062203b7739fb94aa3577a6173fa36f0cec60e55ce714402b36ffa28",
                10780597955806233527,
            ),
            (
                rand_present,
                201,
                "0008faf113e0b071f5f9d5d6e1dc9321890ecb7e81059f07dedbd3dec5e902bb",
                2527713141239921,
            ),
            (
                rand_present,
                u64::MAX,
                "6f8096ffd12d6c2fe93d8bb12c6b9544e6aa00ed8ee8fcdbe5ebec12000d5dcd",
                8034587760699206703,
            ),
            (
                "",
                0,
                "d8430e5471f4fba3c3c67a253f15dc72588d87c364117e1f138e26387050ec60",
                15583314891483970467,
            ),
        ];

        for (rand_b64, nonce, expected_hash, expected_v) in cases {
            let preimage = build_pow_preimage(
                domain,
                chain_id,
                seq,
                digest,
                rand_b64,
                faucet_addr,
                recipient,
                *nonce,
            );
            let hash = argon2d_pow_hash(&preimage, salt).expect("argon2d hash");
            assert_eq!(hex::encode(hash), *expected_hash, "hash mismatch for nonce={nonce}");
            assert_eq!(hash_first_u64_be(&hash), *expected_v, "v mismatch for nonce={nonce}");
        }

        // Difficulty 256 threshold = 72057594037927936: nonce=201 is valid
        let ch = FaucetChallenge {
            version: 1,
            domain: domain.to_string(),
            algorithm: "argon2d".to_string(),
            argon2_version: 19,
            memory_size: 8192,
            iterations: 1,
            parallelism: 1,
            hash_length: 32,
            salt: salt.to_string(),
            chain_id: chain_id.to_string(),
            checkpoint_seq: seq.to_string(),
            checkpoint_digest: digest.to_string(),
            random_bytes: rand_present.to_string(),
            faucet_address: faucet_addr.to_string(),
            recipient: recipient.to_string(),
            threshold: "72057594037927936".to_string(),
            window_seconds: Some(60),
            amount_mist: Some("1000000000".to_string()),
        };
        assert!(validate_challenge(&ch).is_ok());
    }

    #[tokio::test]
    #[ignore]
    async fn live_faucet_pow_payout_to_backend_wallet() {
        let http = http_reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .expect("http client");
        let before = query_balances(&http, DEFAULT_WALLET_ADDRESS)
            .await
            .expect("query_balances before");
        let digest = request_faucet_sui(&http, DEFAULT_WALLET_ADDRESS)
            .await
            .expect("live request_faucet_sui");
        assert!(!digest.is_empty(), "expected non-empty tx digest");
        println!("Live faucet payout digest: {digest}, SUI before: {}", before.sui_mist);
    }
}
