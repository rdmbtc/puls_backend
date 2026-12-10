use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use alloy::network::EthereumWallet;
use alloy::primitives::{Address, B256, Bytes, U256, keccak256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolCall;
use serde_json::{Value, json};
use tracing::warn;

use crate::reqwest;
use crate::state::{AppState, events};

pub const ARC_CHAIN_ID: u64 = 5042002;
pub const USDC_ADDRESS: &str = "0x3600000000000000000000000000000000000000";
pub const PUBLIC_ARC_RPC: &str = "https://rpc.testnet.arc.network";
pub const IDENTITY_REGISTRY: &str = "0x8004A818BFB912233c491871b3d84c89A494BD9e";
#[allow(dead_code)]
pub const MEMO_CONTRACT: &str = "0x5294E9927c3306DcBaDb03fe70b92e01cCede505";
pub const GAMMA_BASE: &str = "https://gamma-api.polymarket.com";

sol! {
    #[allow(missing_docs)]
    interface IERC20 {
        function balanceOf(address account) external view returns (uint256);
        function allowance(address owner, address spender) external view returns (uint256);
        function approve(address spender, uint256 amount) external returns (bool);
        function transfer(address to, uint256 amount) external returns (bool);
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ILMSRMarket {
        function getMarketInfo() external view returns (
            string memory _slug,
            uint256 _deadline,
            bool _resolved,
            bool _outcome,
            uint256 _yesOutstanding,
            uint256 _noOutstanding
        );
        function getUserPosition(address user) external view returns (
            uint256 _yesShares,
            uint256 _noShares,
            bool _claimed
        );
        function buyYes(uint256 amount) external;
        function buyNo(uint256 amount) external;
        function sellYes(uint256 shares) external;
        function sellNo(uint256 shares) external;
        function calcSellYesUsdc(uint256 shares) external view returns (uint256);
        function calcSellNoUsdc(uint256 shares) external view returns (uint256);
        function claim() external;
        function resolve(bool _outcome) external;
        function owner() external view returns (address);
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface ILMSRFactory {
        function createMarket(string calldata slug, uint256 deadline, uint256 b) external returns (address market);
        function allMarkets() external view returns (address[] memory);
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IUMAAdapter {
        function registerMarket(address market, string calldata question) external;
        function adminResolve(address market, bool outcome) external;
        function getResolution(address market) external view returns (
            bool registered,
            bool requested,
            bool settled,
            uint256 requestTimestamp,
            bytes memory ancillaryData,
            uint8 oracleState
        );
        function bond() external view returns (uint256);
        function liveness() external view returns (uint256);
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IMemoContract {
        function memo(address target, bytes calldata data, bytes32 memoId, bytes calldata memoData) external;
    }

    #[allow(missing_docs)]
    interface IAgentBond {
        function bondCount() external view returns (uint256);
        function totalBondedUsdc() external view returns (uint256);
        function totalSlashedUsdc() external view returns (uint256);
        function totalReturnedUsdc() external view returns (uint256);
        function activeBondedUsdc() external view returns (uint256);
    }

    #[allow(missing_docs)]
    interface IAgentDuel {
        function duelCount() external view returns (uint256);
        function totalDueledUsdc() external view returns (uint256);
        function totalPaidUsdc() external view returns (uint256);
        function lockedUsdc() external view returns (uint256);
        function duelsSettled() external view returns (uint256);
    }

    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IPulsWalrusRegistry {
        struct ProofAnchor {
            bytes32 sha256Hash;
            string morseEntryId;
            string walrusBlobId;
            uint8 proofType;
            uint64 timestamp;
        }

        function anchorProof(
            uint256 marketId,
            bytes32 sha256Hash,
            string calldata morseEntryId,
            string calldata walrusBlobId,
            uint8 proofType
        ) external;

        function getMarketProofs(uint256 marketId) external view returns (ProofAnchor[] memory);
        function isAnchored(uint256 marketId, bytes32 sha256Hash) external view returns (bool);
        function totalProofs() external view returns (uint256);
    }
}

#[derive(Clone, Debug)]
pub struct MarketOnChainInfo {
    #[allow(dead_code)]
    pub slug: String,
    pub deadline: u64,
    pub resolved: bool,
    pub outcome: bool,
    pub yes_outstanding: u128,
    pub no_outstanding: u128,
}

#[derive(Clone, Debug)]
pub struct UserOnChainPos {
    pub yes_shares: u128,
    pub no_shares: u128,
    pub claimed: bool,
}

pub fn rpc_urls() -> Vec<String> {
    let mut urls = Vec::new();
    for var in ["ARC_RPC_URL", "RPC_URL", "ARC_PUBLIC_RPC_URL"] {
        if let Ok(u) = std::env::var(var) {
            let trimmed = u.trim().to_string();
            if !trimmed.is_empty() && !urls.contains(&trimmed) {
                urls.push(trimmed);
            }
        }
    }
    if !urls.iter().any(|u| u == PUBLIC_ARC_RPC) {
        urls.push(PUBLIC_ARC_RPC.to_string());
    }
    urls
}

static EOA_TX_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn eoa_tx_lock() -> &'static tokio::sync::Mutex<()> {
    EOA_TX_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

static READ_PROVIDERS: OnceLock<RwLock<HashMap<String, DynProvider>>> = OnceLock::new();

#[allow(dead_code)]
pub fn cached_read_provider(url: &str) -> Result<DynProvider, String> {
    let map = READ_PROVIDERS.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(p) = map.read().expect("providers rwlock poisoned").get(url) {
        return Ok(p.clone());
    }
    let parsed: reqwest::Url = url
        .parse()
        .map_err(|e| format!("Invalid RPC URL: {e}"))?;
    let provider = ProviderBuilder::new().connect_http(parsed).erased();
    let mut g = map.write().expect("providers rwlock poisoned");
    let entry = g.entry(url.to_string()).or_insert_with(|| provider.clone());
    Ok(entry.clone())
}

pub fn normalize_tx_hash(raw: &str) -> String {
    let clean = raw.trim();
    if !clean.starts_with("0x") && !clean.starts_with("0X") {
        return clean.to_string();
    }
    let hex_part = &clean[2..];
    if hex_part.len() < 64 {
        format!("0x{:0>64}", hex_part)
    } else {
        clean.to_string()
    }
}

pub async fn rpc_json_call(state: &AppState, method: &str, params: Value) -> Result<Value, String> {
    let urls = rpc_urls();
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });

    for url in urls {
        let req = state
            .http
            .post(&url)
            .timeout(Duration::from_secs(8))
            .json(&payload);
        match req.send().await {
            Ok(resp) => {
                if resp.status().as_u16() == 429 || !resp.status().is_success() {
                    continue;
                }
                if let Ok(parsed) = resp.json::<Value>().await {
                    if parsed.get("error").is_some() {
                        continue;
                    }
                    return Ok(parsed);
                }
            }
            Err(_) => continue,
        }
    }
    Err(format!("All Arc RPC nodes failed for {method}"))
}

pub async fn eth_call_failover(
    state: &AppState,
    to: &str,
    calldata: &[u8],
) -> Result<Bytes, String> {
    let hex_data = format!("0x{}", hex::encode(calldata));
    let res = rpc_json_call(
        state,
        "eth_call",
        json!([{ "to": to, "data": hex_data }, "latest"]),
    )
    .await?;
    let hex_str = res
        .get("result")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing eth_call result".to_string())?;
    let clean = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    let bytes = hex::decode(clean).map_err(|e| format!("Invalid eth_call hex result: {e}"))?;
    Ok(Bytes::from(bytes))
}

pub async fn get_block_number(state: &AppState) -> Result<u64, String> {
    let res = rpc_json_call(state, "eth_blockNumber", json!([])).await?;
    let hex_str = res
        .get("result")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing block number".to_string())?;
    let clean = hex_str.strip_prefix("0x").unwrap_or(hex_str);
    u64::from_str_radix(clean, 16).map_err(|e| format!("Invalid block hex: {e}"))
}

pub async fn get_transaction_receipt(
    state: &AppState,
    tx_hash: &str,
) -> Result<Option<Value>, String> {
    let norm = normalize_tx_hash(tx_hash);
    let res = rpc_json_call(state, "eth_getTransactionReceipt", json!([norm])).await?;
    match res.get("result") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(v.clone())),
    }
}

pub async fn get_usdc_balance_micro(state: &AppState, address: &str) -> Result<u128, String> {
    let addr: Address = address
        .trim()
        .parse()
        .map_err(|e| format!("Invalid address {address}: {e}"))?;
    let call = IERC20::balanceOfCall { account: addr };
    let calldata = call.abi_encode();

    let urls = rpc_urls();
    let hex_data = format!("0x{}", hex::encode(&calldata));
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_call",
        "params": [{ "to": USDC_ADDRESS, "data": hex_data }, "latest"],
    });

    let mut decoded_ok = false;
    let mut last_err = String::from("No Arc RPC URLs configured");
    for (idx, url) in urls.iter().enumerate() {
        for attempt in 0..3 {
            let Ok(resp) = state
                .http
                .post(url)
                .timeout(Duration::from_secs(6))
                .json(&payload)
                .send()
                .await
            else {
                last_err = format!("RPC request error on {url}");
                break;
            };
            let code = resp.status().as_u16();
            if code == 429 && attempt < 2 {
                last_err = format!("RPC HTTP 429 on {url}");
                tokio::time::sleep(Duration::from_millis(450 * (attempt + 1) as u64)).await;
                continue;
            }
            if !resp.status().is_success() {
                last_err = format!("RPC HTTP {code} on {url}");
                break;
            }
            if let Ok(parsed) = resp.json::<Value>().await
                && let Some(hex_res) = parsed.get("result").and_then(Value::as_str)
                && let Ok(raw_bytes) = hex::decode(hex_res.strip_prefix("0x").unwrap_or(hex_res))
                && let Ok(val) = IERC20::balanceOfCall::abi_decode_returns(&raw_bytes)
            {
                let micro = val.to::<u128>();
                decoded_ok = true;
                // Match server.js line 2045: if primary RPC returns 0, double-check fallback RPC.
                if micro == 0 && idx + 1 < urls.len() {
                    break;
                }
                return Ok(micro);
            }
            last_err = format!("Invalid balanceOf JSON from {url}");
            break;
        }
    }
    if decoded_ok {
        Ok(0)
    } else {
        Err(last_err)
    }
}

pub async fn read_allowance(state: &AppState, owner: &str, spender: &str) -> Result<U256, String> {
    let cache_key = format!("{}:{}", owner.to_lowercase(), spender.to_lowercase());
    let val = state
        .allowance_cache
        .get_or_fetch(&cache_key, || async {
            let o: Address = owner
                .trim()
                .parse()
                .map_err(|e| format!("Invalid owner: {e}"))?;
            let s: Address = spender
                .trim()
                .parse()
                .map_err(|e| format!("Invalid spender: {e}"))?;
            let call = IERC20::allowanceCall {
                owner: o,
                spender: s,
            };
            let raw = eth_call_failover(state, USDC_ADDRESS, &call.abi_encode()).await?;
            let amt = IERC20::allowanceCall::abi_decode_returns(&raw)
                .map_err(|e| format!("allowance decode failed: {e}"))?;
            Ok(Value::String(amt.to_string()))
        })
        .await?;
    val.as_str()
        .unwrap_or("0")
        .parse::<U256>()
        .map_err(|e| format!("allowance parse error: {e}"))
}

pub async fn get_market_info_cached(
    state: &AppState,
    contract_address: &str,
) -> Result<MarketOnChainInfo, String> {
    let key = contract_address.trim().to_lowercase();
    let val = state
        .market_info_cache
        .get_or_fetch(&key, || async {
            let call = ILMSRMarket::getMarketInfoCall {};
            let raw = eth_call_failover(state, contract_address, &call.abi_encode()).await?;
            let out = ILMSRMarket::getMarketInfoCall::abi_decode_returns(&raw)
                .map_err(|e| format!("getMarketInfo decode: {e}"))?;
            Ok(json!({
                "slug": out._slug,
                "deadline": out._deadline.to::<u64>(),
                "resolved": out._resolved,
                "outcome": out._outcome,
                "yesOutstanding": out._yesOutstanding.to::<u128>().to_string(),
                "noOutstanding": out._noOutstanding.to::<u128>().to_string(),
            }))
        })
        .await?;

    Ok(MarketOnChainInfo {
        slug: val
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        deadline: val.get("deadline").and_then(Value::as_u64).unwrap_or(0),
        resolved: val
            .get("resolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        outcome: val.get("outcome").and_then(Value::as_bool).unwrap_or(false),
        yes_outstanding: val
            .get("yesOutstanding")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        no_outstanding: val
            .get("noOutstanding")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
    })
}

pub async fn get_user_position(
    state: &AppState,
    contract_address: &str,
    user_address: &str,
) -> Result<UserOnChainPos, String> {
    let u: Address = user_address
        .trim()
        .parse()
        .map_err(|e| format!("Invalid address: {e}"))?;
    let call = ILMSRMarket::getUserPositionCall { user: u };
    let raw = eth_call_failover(state, contract_address, &call.abi_encode()).await?;
    let out = ILMSRMarket::getUserPositionCall::abi_decode_returns(&raw)
        .map_err(|e| format!("getUserPosition decode: {e}"))?;
    Ok(UserOnChainPos {
        yes_shares: out._yesShares.to::<u128>(),
        no_shares: out._noShares.to::<u128>(),
        claimed: out._claimed,
    })
}

/// Quote expected USDC payout for selling `shares_micro` on-chain (`calcSellYesUsdc` / `calcSellNoUsdc`).
/// Returns `None` if the contract is a legacy `PulsMarket` without `calcSell*Usdc` view methods.
pub async fn quote_sell_usdc(
    state: &AppState,
    contract_address: &str,
    is_yes: bool,
    shares_micro: u128,
) -> Result<Option<u128>, String> {
    let calldata = if is_yes {
        ILMSRMarket::calcSellYesUsdcCall {
            shares: U256::from(shares_micro),
        }
        .abi_encode()
    } else {
        ILMSRMarket::calcSellNoUsdcCall {
            shares: U256::from(shares_micro),
        }
        .abi_encode()
    };
    let urls = rpc_urls();
    let hex_data = format!("0x{}", hex::encode(&calldata));
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "eth_call",
        "params": [{ "to": contract_address, "data": hex_data }, "latest"],
    });
    for url in urls {
        let Ok(resp) = state
            .http
            .post(&url)
            .timeout(Duration::from_secs(6))
            .json(&payload)
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        if let Ok(parsed) = resp.json::<Value>().await {
            if let Some(err) = parsed.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("reverted")
                    .to_string();
                return Err(msg);
            }
            if let Some(res_hex) = parsed.get("result").and_then(Value::as_str)
                && let Ok(bytes) = hex::decode(res_hex.strip_prefix("0x").unwrap_or(res_hex))
                && let Ok(val) = ILMSRMarket::calcSellYesUsdcCall::abi_decode_returns(&bytes)
            {
                return Ok(Some(val.to::<u128>()));
            }
            return Ok(None);
        }
    }
    Ok(None)
}

/// Execute many `eth_call`s concurrently via JSON-RPC batching (chunks of 25 with 429 retry).
pub async fn rpc_batch_eth_calls(
    state: &AppState,
    calls: &[(String, Vec<u8>)],
) -> Vec<Option<Bytes>> {
    if calls.is_empty() {
        return Vec::new();
    }
    let mut results = vec![None; calls.len()];
    let urls = rpc_urls();
    let chunk_size = 25usize;
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
    let mut join_set = tokio::task::JoinSet::new();

    for (chunk_idx, chunk) in calls.chunks(chunk_size).enumerate() {
        let base_idx = chunk_idx * chunk_size;
        let payload: Vec<Value> = chunk
            .iter()
            .enumerate()
            .map(|(i, (to, data))| {
                json!({
                    "jsonrpc": "2.0",
                    "id": base_idx + i,
                    "method": "eth_call",
                    "params": [{
                        "to": to,
                        "data": format!("0x{}", hex::encode(data)),
                    }, "latest"]
                })
            })
            .collect();
        let http = state.http.clone();
        let urls_cloned = urls.clone();
        let sem_c = std::sync::Arc::clone(&sem);
        join_set.spawn(async move {
            let _permit = sem_c.acquire_owned().await;
            let mut decoded: Vec<(usize, Option<Bytes>)> = Vec::new();
            for url in urls_cloned {
                let mut ok_done = false;
                for attempt in 0..3 {
                    let Ok(resp) = http
                        .post(&url)
                        .timeout(Duration::from_secs(10))
                        .json(&payload)
                        .send()
                        .await
                    else {
                        break;
                    };
                    if resp.status().as_u16() == 429 && attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(550 * (attempt + 1) as u64)).await;
                        continue;
                    }
                    if !resp.status().is_success() {
                        break;
                    }
                    if let Ok(Value::Array(arr)) = resp.json::<Value>().await {
                        for item in arr {
                            if let Some(id) = item.get("id").and_then(Value::as_u64)
                                && item.get("error").is_none()
                                && let Some(res_hex) = item.get("result").and_then(Value::as_str)
                                && let Ok(raw) =
                                    hex::decode(res_hex.strip_prefix("0x").unwrap_or(res_hex))
                            {
                                decoded.push((id as usize, Some(Bytes::from(raw))));
                            }
                        }
                        ok_done = true;
                    }
                    break;
                }
                if ok_done {
                    break;
                }
            }
            decoded
        });
    }

    while let Some(Ok(chunk_res)) = join_set.join_next().await {
        for (idx, bytes_opt) in chunk_res {
            if idx < results.len() {
                results[idx] = bytes_opt;
            }
        }
    }
    results
}

/// Batch-fetch `getMarketInfo()` across many contracts using cache + parallel JSON-RPC batches.
pub async fn batch_get_market_info(
    state: &AppState,
    contracts: &[String],
) -> std::collections::HashMap<String, MarketOnChainInfo> {
    let mut out = std::collections::HashMap::new();
    let mut missing = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for c in contracts {
        let low = c.trim().to_lowercase();
        if !low.starts_with("0x") || low.len() != 42 || !seen.insert(low.clone()) {
            continue;
        }
        if let Some(val) = state.market_info_cache.get(&low).await {
            out.insert(
                low,
                MarketOnChainInfo {
                    slug: val
                        .get("slug")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    deadline: val.get("deadline").and_then(Value::as_u64).unwrap_or(0),
                    resolved: val
                        .get("resolved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    outcome: val.get("outcome").and_then(Value::as_bool).unwrap_or(false),
                    yes_outstanding: val
                        .get("yesOutstanding")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0),
                    no_outstanding: val
                        .get("noOutstanding")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0),
                },
            );
        } else {
            missing.push(c.trim().to_string());
        }
    }

    if !missing.is_empty() {
        let calldata = ILMSRMarket::getMarketInfoCall {}.abi_encode();
        let reqs: Vec<(String, Vec<u8>)> = missing
            .iter()
            .map(|addr| (addr.clone(), calldata.clone()))
            .collect();
        let resps = rpc_batch_eth_calls(state, &reqs).await;
        for (addr, raw_opt) in missing.into_iter().zip(resps) {
            let Some(raw) = raw_opt else { continue };
            let Ok(dec) = ILMSRMarket::getMarketInfoCall::abi_decode_returns(&raw) else {
                continue;
            };
            let key = addr.to_lowercase();
            let cached_val = json!({
                "slug": dec._slug,
                "deadline": dec._deadline.to::<u64>(),
                "resolved": dec._resolved,
                "outcome": dec._outcome,
                "yesOutstanding": dec._yesOutstanding.to::<u128>().to_string(),
                "noOutstanding": dec._noOutstanding.to::<u128>().to_string(),
            });
            state.market_info_cache.set(key.clone(), cached_val).await;
            out.insert(
                key,
                MarketOnChainInfo {
                    slug: dec._slug,
                    deadline: dec._deadline.to::<u64>(),
                    resolved: dec._resolved,
                    outcome: dec._outcome,
                    yes_outstanding: dec._yesOutstanding.to::<u128>(),
                    no_outstanding: dec._noOutstanding.to::<u128>(),
                },
            );
        }
    }
    out
}

/// Batch-fetch `getUserPosition(address)` across `(contract, user_address)` pairs via JSON-RPC batch.
pub async fn batch_get_user_positions(
    state: &AppState,
    pairs: &[(String, String)],
) -> std::collections::HashMap<(String, String), UserOnChainPos> {
    let mut out = std::collections::HashMap::new();
    let mut reqs = Vec::new();
    let mut keys = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for (contract, user_addr) in pairs {
        let c_low = contract.trim().to_lowercase();
        let u_low = user_addr.trim().to_lowercase();
        if !seen.insert((c_low.clone(), u_low.clone())) {
            continue;
        }
        let Ok(u) = user_addr.trim().parse::<Address>() else {
            continue;
        };
        let calldata = ILMSRMarket::getUserPositionCall { user: u }.abi_encode();
        reqs.push((contract.trim().to_string(), calldata));
        keys.push((c_low, u_low));
    }

    if reqs.is_empty() {
        return out;
    }
    let resps = rpc_batch_eth_calls(state, &reqs).await;
    for (k, raw_opt) in keys.into_iter().zip(resps) {
        let Some(raw) = raw_opt else { continue };
        let Ok(dec) = ILMSRMarket::getUserPositionCall::abi_decode_returns(&raw) else {
            continue;
        };
        out.insert(
            k,
            UserOnChainPos {
                yes_shares: dec._yesShares.to::<u128>(),
                no_shares: dec._noShares.to::<u128>(),
                claimed: dec._claimed,
            },
        );
    }
    out
}

pub fn admin_signer() -> Option<PrivateKeySigner> {
    let raw = std::env::var("PRIVATE_KEY").ok()?.trim().to_string();
    if raw.is_empty() {
        return None;
    }
    raw.parse::<PrivateKeySigner>().ok()
}

pub fn admin_address() -> Option<String> {
    admin_signer().map(|s| format!("{:?}", s.address()))
}

pub async fn get_treasury_usdc_balance(state: &AppState) -> Option<f64> {
    let addr = admin_address()?;
    let micro = get_usdc_balance_micro(state, &addr).await.ok()?;
    Some((micro as f64) / 1_000_000.0)
}

/// Deploy or return existing LMSRMarket contract address for `slug` via LMSRMarketFactory.
pub async fn get_or_deploy_market(
    state: &AppState,
    slug: &str,
    deadline_secs: u64,
) -> Result<String, String> {
    if let Some(m) = state.puls_cache.market_by_slug(slug)
        && let Some(addr) = m.get("contract_address").and_then(Value::as_str)
        && !addr.is_empty()
    {
        return Ok(addr.to_string());
    }

    let _guard = state.deploy_lock.lock().await;
    let _eoa_guard = eoa_tx_lock().lock().await;
    if let Some(m) = state.puls_cache.market_by_slug(slug)
        && let Some(addr) = m.get("contract_address").and_then(Value::as_str)
        && !addr.is_empty()
    {
        return Ok(addr.to_string());
    }

    let factory_str = std::env::var("FACTORY_ADDRESS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "FACTORY_ADDRESS not set in backend".to_string())?;
    let factory_addr: Address = factory_str
        .parse()
        .map_err(|e| format!("Invalid FACTORY_ADDRESS: {e}"))?;

    let signer =
        admin_signer().ok_or_else(|| "Admin wallet credentials not configured".to_string())?;
    let admin_addr = signer.address();
    let wallet = EthereumWallet::from(signer);
    let rpc_url: reqwest::Url = rpc_urls()
        .into_iter()
        .next()
        .unwrap_or_else(|| PUBLIC_ARC_RPC.to_string())
        .parse()
        .map_err(|e| format!("Invalid RPC URL: {e}"))?;
    let provider = ProviderBuilder::new().wallet(wallet).connect_http(rpc_url);

    let b_usdc = std::env::var("MARKET_LIQUIDITY_B")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 1.0)
        .unwrap_or(10.0);
    let b_micro = (b_usdc * 1_000_000.0).round() as u128;
    let initial_cost = U256::from(((b_micro as f64) * std::f64::consts::LN_2).round() as u128);

    let allowance = read_allowance(state, &format!("{admin_addr:?}"), &factory_str).await?;
    let usdc_addr: Address = USDC_ADDRESS.parse().expect("valid USDC address");
    if allowance < initial_cost {
        let calldata = IERC20::approveCall {
            spender: factory_addr,
            amount: U256::MAX,
        }
        .abi_encode();
        let tx = alloy::rpc::types::TransactionRequest::default()
            .to(usdc_addr)
            .input(calldata.into());
        let pending = provider
            .send_transaction(tx)
            .await
            .map_err(|e| format!("USDC approve failed: {e}"))?;
        let _ = pending
            .get_receipt()
            .await
            .map_err(|e| format!("Approve receipt failed: {e}"))?;
    }

    let bal = get_usdc_balance_micro(state, &format!("{admin_addr:?}")).await?;
    if U256::from(bal) < initial_cost {
        return Err(format!(
            "Deployer has insufficient USDC ({bal} < {initial_cost}) to deploy market {slug}"
        ));
    }

    let factory = ILMSRFactory::new(factory_addr, &provider);
    let mut create_err = String::new();
    let mut created = false;
    for attempt in 0..3 {
        match factory
            .createMarket(
                slug.to_string(),
                U256::from(deadline_secs),
                U256::from(b_micro),
            )
            .send()
            .await
        {
            Ok(pending) => {
                let _receipt = pending
                    .get_receipt()
                    .await
                    .map_err(|e| format!("createMarket receipt failed: {e}"))?;
                created = true;
                break;
            }
            Err(e) => {
                create_err = format!("createMarket failed: {e}");
                if create_err.contains("429") && attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(1200 * (attempt + 1) as u64)).await;
                    continue;
                }
                return Err(create_err);
            }
        }
    }
    if !created {
        return Err(create_err);
    }

    let all_markets = factory
        .allMarkets()
        .call()
        .await
        .map_err(|e| format!("allMarkets failed: {e}"))?;
    let deployed = all_markets
        .last()
        .ok_or_else(|| "Failed to retrieve deployed market address from factory".to_string())?;
    let deployed_str = format!("{deployed:?}");

    // Persist + broadcast
    if let Some(pool) = state.pg.as_ref() {
        let _ = sqlx::query(
            "INSERT INTO deployed_markets (slug, contract_address, deadline, resolved, outcome) \
             VALUES ($1, $2, $3, false, false) \
             ON CONFLICT (slug) DO UPDATE SET contract_address = EXCLUDED.contract_address, deadline = EXCLUDED.deadline",
        )
        .bind(slug)
        .bind(&deployed_str)
        .bind(deadline_secs as i64)
        .execute(pool)
        .await;
    }

    state.emit_event(
        events::MARKET_ACTIVATED,
        json!({
            "slug": slug,
            "contract_address": deployed_str,
            "deadline": deadline_secs,
            "resolved": false,
            "outcome": false,
        }),
    );

    Ok(deployed_str)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnchorReceipt {
    pub tx_hash: String,
    pub block_number: String,
    pub relayer: String,
    pub registry_address: String,
    pub chain_id: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketProofItem {
    pub sha256_hash: String,
    pub morse_entry_id: String,
    pub walrus_blob_id: String,
    pub proof_type: u8,
    pub timestamp: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentBetReceipt {
    pub agent_address: String,
    pub market_address: String,
    pub side: String,
    pub amount_usdc: String,
    pub amount_units: String,
    pub usdc_decimals: u8,
    pub usdc_address: String,
    pub approve_tx_hash: Option<String>,
    pub bet_tx_hash: String,
    pub block_number: String,
    pub chain_id: u64,
}

fn relayer_signer() -> Option<PrivateKeySigner> {
    std::env::var("RELAYER_PRIVATE_KEY")
        .or_else(|_| std::env::var("PRIVATE_KEY"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<PrivateKeySigner>().ok())
}

fn registry_address_from_env() -> Result<Address, String> {
    let raw = std::env::var("PULS_WALRUS_REGISTRY_ADDRESS")
        .or_else(|_| std::env::var("WALRUS_REGISTRY_ADDRESS"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "PulsWalrusRegistry address not configured (set PULS_WALRUS_REGISTRY_ADDRESS)"
                .to_string()
        })?;
    raw.parse::<Address>()
        .map_err(|e| format!("Invalid PulsWalrusRegistry address: {e}"))
}

/// Anchor a cryptographic proof hash on `PulsWalrusRegistry.sol` (Arc Testnet).
pub async fn anchor_walrus_proof_onchain(
    market_id: u64,
    sha256_hex_str: &str,
    morse_entry_id: &str,
    walrus_blob_id: &str,
    proof_type: u8,
) -> Result<AnchorReceipt, String> {
    let registry_addr = registry_address_from_env()?;
    let signer = relayer_signer().ok_or_else(|| {
        "Relayer wallet not configured (set RELAYER_PRIVATE_KEY or PRIVATE_KEY)".to_string()
    })?;
    let relayer_addr = signer.address();
    let wallet = EthereumWallet::from(signer);
    let rpc_url: reqwest::Url = rpc_urls()
        .into_iter()
        .next()
        .unwrap_or_else(|| PUBLIC_ARC_RPC.to_string())
        .parse()
        .map_err(|e| format!("Invalid RPC URL: {e}"))?;
    let provider = ProviderBuilder::new().wallet(wallet).connect_http(rpc_url);

    let clean_hash = sha256_hex_str.strip_prefix("0x").unwrap_or(sha256_hex_str);
    let hash_bytes = hex::decode(clean_hash).unwrap_or_default();
    let hash_b256 = if hash_bytes.len() == 32 {
        B256::from_slice(&hash_bytes)
    } else {
        keccak256(walrus_blob_id.as_bytes())
    };

    let _eoa_guard = eoa_tx_lock().lock().await;
    let reg = IPulsWalrusRegistry::new(registry_addr, &provider);
    let mut receipt_opt = None;
    let mut last_err = String::new();
    for attempt in 0..3 {
        match reg
            .anchorProof(
                U256::from(market_id),
                hash_b256,
                morse_entry_id.to_string(),
                walrus_blob_id.to_string(),
                proof_type,
            )
            .send()
            .await
        {
            Ok(pending) => {
                receipt_opt = Some(
                    pending
                        .get_receipt()
                        .await
                        .map_err(|e| format!("anchorProof receipt failed: {e}"))?,
                );
                break;
            }
            Err(e) => {
                last_err = format!("anchorProof tx failed: {e}");
                if last_err.contains("429") && attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(1200 * (attempt + 1) as u64)).await;
                    continue;
                }
                return Err(last_err);
            }
        }
    }
    let receipt = receipt_opt.ok_or(last_err)?;

    Ok(AnchorReceipt {
        tx_hash: format!("{:#x}", receipt.transaction_hash),
        block_number: receipt.block_number.unwrap_or(0).to_string(),
        relayer: format!("{relayer_addr:#x}"),
        registry_address: format!("{registry_addr:#x}"),
        chain_id: ARC_CHAIN_ID,
    })
}

/// Read anchored Walrus proofs for a market from `PulsWalrusRegistry.sol`.
pub async fn get_market_proofs(
    state: &AppState,
    market_id: u64,
) -> Result<Vec<MarketProofItem>, String> {
    let registry_addr = registry_address_from_env()?;
    let reg_str = format!("{registry_addr:#x}");
    let calldata = IPulsWalrusRegistry::getMarketProofsCall {
        marketId: U256::from(market_id),
    }
    .abi_encode();
    let raw = eth_call_failover(state, &reg_str, &calldata).await?;
    let proofs = IPulsWalrusRegistry::getMarketProofsCall::abi_decode_returns(&raw)
        .map_err(|e| format!("getMarketProofs decode failed: {e}"))?;

    Ok(proofs
        .into_iter()
        .map(|p| MarketProofItem {
            sha256_hash: format!("{:#x}", p.sha256Hash),
            morse_entry_id: p.morseEntryId,
            walrus_blob_id: p.walrusBlobId,
            proof_type: p.proofType,
            timestamp: p.timestamp,
        })
        .collect())
}

/// Read total proof count from `PulsWalrusRegistry.sol`.
pub async fn get_walrus_registry_total(state: &AppState) -> Result<u64, String> {
    let registry_addr = registry_address_from_env()?;
    let reg_str = format!("{registry_addr:#x}");
    let calldata = IPulsWalrusRegistry::totalProofsCall {}.abi_encode();
    let raw = eth_call_failover(state, &reg_str, &calldata).await?;
    let total = IPulsWalrusRegistry::totalProofsCall::abi_decode_returns(&raw)
        .map_err(|e| format!("totalProofs decode failed: {e}"))?;
    Ok(total.try_into().unwrap_or(u64::MAX))
}

/// Verify on-chain via `eth_call` whether `(marketId, sha256Hash)` is anchored in `PulsWalrusRegistry.sol`.
pub async fn is_walrus_proof_anchored(
    state: &AppState,
    market_id: u64,
    sha256_hex: &str,
) -> Result<bool, String> {
    let registry_addr = registry_address_from_env()?;
    let reg_str = format!("{registry_addr:#x}");
    let clean = sha256_hex.trim().strip_prefix("0x").unwrap_or(sha256_hex.trim());
    let bytes = hex::decode(clean).map_err(|e| format!("Invalid sha256 hex: {e}"))?;
    if bytes.len() != 32 {
        return Err("sha256 hash must be 32 bytes".to_string());
    }
    let hash_b256 = B256::from_slice(&bytes);
    let calldata = IPulsWalrusRegistry::isAnchoredCall {
        marketId: U256::from(market_id),
        sha256Hash: hash_b256,
    }
    .abi_encode();
    let raw = eth_call_failover(state, &reg_str, &calldata).await?;
    IPulsWalrusRegistry::isAnchoredCall::abi_decode_returns(&raw)
        .map_err(|e| format!("isAnchored decode failed: {e}"))
}

/// Execute a direct 6-decimal USDC bet from the relayer/agent EOA on Arc Testnet.
pub async fn execute_direct_agent_bet(
    market_address: &str,
    side: &str,
    amount_usdc: &str,
) -> Result<AgentBetReceipt, String> {
    let signer = relayer_signer().ok_or_else(|| {
        "Relayer wallet not configured (set RELAYER_PRIVATE_KEY or PRIVATE_KEY)".to_string()
    })?;
    let agent_addr = signer.address();
    let market_addr: Address = market_address
        .trim()
        .parse()
        .map_err(|e| format!("Invalid marketAddress: {e}"))?;
    let usdc_addr: Address = USDC_ADDRESS.parse().expect("valid USDC address");

    let parsed = alloy::primitives::utils::parse_units(amount_usdc.trim(), 6)
        .map_err(|e| format!("Invalid USDC amount: {e}"))?;
    let amount_units: U256 = parsed.into();
    if amount_units.is_zero() {
        return Err("Bet amount must be greater than 0 USDC".to_string());
    }

    let wallet = EthereumWallet::from(signer);
    let rpc_url: reqwest::Url = rpc_urls()
        .into_iter()
        .next()
        .unwrap_or_else(|| PUBLIC_ARC_RPC.to_string())
        .parse()
        .map_err(|e| format!("Invalid RPC URL: {e}"))?;
    let provider = ProviderBuilder::new().wallet(wallet).connect_http(rpc_url);

    let bal_call = IERC20::balanceOfCall {
        account: agent_addr,
    }
    .abi_encode();
    let bal_raw = provider
        .call(
            alloy::rpc::types::TransactionRequest::default()
                .to(usdc_addr)
                .input(bal_call.into()),
        )
        .await
        .map_err(|e| format!("USDC balanceOf failed: {e}"))?;
    let balance = if bal_raw.len() >= 32 {
        U256::from_be_slice(&bal_raw[bal_raw.len() - 32..])
    } else {
        U256::ZERO
    };
    if balance < amount_units {
        return Err(format!(
            "Insufficient USDC balance on Arc Testnet: have {balance} units, need {amount_units} units"
        ));
    }

    let allow_call = IERC20::allowanceCall {
        owner: agent_addr,
        spender: market_addr,
    }
    .abi_encode();
    let allow_raw = provider
        .call(
            alloy::rpc::types::TransactionRequest::default()
                .to(usdc_addr)
                .input(allow_call.into()),
        )
        .await
        .map_err(|e| format!("USDC allowance failed: {e}"))?;
    let allowance = if allow_raw.len() >= 32 {
        U256::from_be_slice(&allow_raw[allow_raw.len() - 32..])
    } else {
        U256::ZERO
    };

    let mut approve_tx_hash = None;
    if allowance < amount_units {
        let approve_data = IERC20::approveCall {
            spender: market_addr,
            amount: amount_units,
        }
        .abi_encode();
        let pending = provider
            .send_transaction(
                alloy::rpc::types::TransactionRequest::default()
                    .to(usdc_addr)
                    .input(approve_data.into()),
            )
            .await
            .map_err(|e| format!("USDC approve failed: {e}"))?;
        let receipt = pending
            .get_receipt()
            .await
            .map_err(|e| format!("USDC approve receipt failed: {e}"))?;
        approve_tx_hash = Some(format!("{:#x}", receipt.transaction_hash));
    }

    let market = ILMSRMarket::new(market_addr, &provider);
    let pending_bet = if side.eq_ignore_ascii_case("NO") {
        market.buyNo(amount_units).send().await
    } else {
        market.buyYes(amount_units).send().await
    }
    .map_err(|e| format!("LMSR bet send failed: {e}"))?;
    let bet_receipt = pending_bet
        .get_receipt()
        .await
        .map_err(|e| format!("LMSR bet receipt failed: {e}"))?;

    Ok(AgentBetReceipt {
        agent_address: format!("{agent_addr:#x}"),
        market_address: format!("{market_addr:#x}"),
        side: if side.eq_ignore_ascii_case("NO") {
            "NO".to_string()
        } else {
            "YES".to_string()
        },
        amount_usdc: amount_usdc.to_string(),
        amount_units: amount_units.to_string(),
        usdc_decimals: 6,
        usdc_address: USDC_ADDRESS.to_string(),
        approve_tx_hash,
        bet_tx_hash: format!("{:#x}", bet_receipt.transaction_hash),
        block_number: bet_receipt.block_number.unwrap_or(0).to_string(),
        chain_id: ARC_CHAIN_ID,
    })
}

/// Resilient Polymarket Gamma API client matching `lib/polymarket_client.js` (retries + stale cache).
pub async fn fetch_gamma(state: &AppState, path: &str) -> Result<Value, String> {
    let retries: usize = std::env::var("GAMMA_RETRIES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let timeout_ms: u64 = std::env::var("GAMMA_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8000);
    let stale_ttl_secs: u64 = std::env::var("GAMMA_STALE_TTL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|ms| ms / 1000)
        .unwrap_or(600);

    let url = format!("{GAMMA_BASE}{path}");
    let mut last_err = String::from("Gamma fetch failed");

    for attempt in 0..retries {
        match state
            .http
            .get(&url)
            .timeout(Duration::from_millis(timeout_ms))
            .header("Accept", "application/json")
            .header("User-Agent", "PulsBackend-Rust/1.0")
            .send()
            .await
        {
            Ok(resp) => {
                if resp.status().as_u16() == 429 {
                    let retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(1)
                        .min(5);
                    tokio::time::sleep(Duration::from_secs(retry_after)).await;
                    last_err = "Gamma HTTP 429 rate limited".to_string();
                    continue;
                }
                if resp.status().as_u16() == 404 {
                    return Err("Gamma HTTP 404".to_string());
                }
                if !resp.status().is_success() {
                    last_err = format!("Gamma HTTP {}", resp.status());
                } else if let Ok(data) = resp.json::<Value>().await {
                    let mut g = state.gamma_cache.write().expect("gamma rwlock poisoned");
                    if g.len() > 200 {
                        g.clear();
                    }
                    g.insert(path.to_string(), (Instant::now(), data.clone()));
                    return Ok(data);
                } else {
                    last_err = "Gamma invalid JSON".to_string();
                }
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
        if attempt + 1 < retries {
            tokio::time::sleep(Duration::from_millis(250 * (1 << attempt))).await;
        }
    }

    let stale = {
        let g = state.gamma_cache.read().expect("gamma rwlock poisoned");
        g.get(path).and_then(|(ts, data)| {
            if ts.elapsed().as_secs() <= stale_ttl_secs {
                Some(data.clone())
            } else {
                None
            }
        })
    };
    if let Some(cached) = stale {
        warn!("[gamma] serving stale cached data for {path} after error: {last_err}");
        return Ok(cached);
    }

    Err(last_err)
}

pub fn display_prices(onchain_yes: Option<f64>, pm_yes: Option<f64>) -> (f64, f64) {
    if let Some(pm) = pm_yes
        && pm.is_finite()
        && (0.0..=1.0).contains(&pm)
    {
        return (pm, 1.0 - pm);
    }
    if let Some(oc) = onchain_yes
        && oc.is_finite()
        && (0.0..=1.0).contains(&oc)
    {
        return (oc, 1.0 - oc);
    }
    (0.5, 0.5)
}

async fn send_admin_tx(to: Address, calldata: Bytes, label: &str) -> Result<String, String> {
    let _eoa_guard = eoa_tx_lock().lock().await;
    let signer = admin_signer()
        .ok_or_else(|| "Admin wallet credentials (PRIVATE_KEY) not configured".to_string())?;
    let wallet = EthereumWallet::from(signer);
    let mut last_err = String::from("No RPC URLs available");
    for raw_url in rpc_urls() {
        let Ok(rpc_url) = raw_url.parse::<reqwest::Url>() else {
            continue;
        };
        for attempt in 0..3 {
            let provider = ProviderBuilder::new()
                .wallet(wallet.clone())
                .connect_http(rpc_url.clone());
            let tx = alloy::rpc::types::TransactionRequest::default()
                .to(to)
                .input(calldata.clone().into());
            match provider.send_transaction(tx).await {
                Ok(pending) => {
                    let rc = pending
                        .get_receipt()
                        .await
                        .map_err(|e| format!("{label} receipt failed: {e}"))?;
                    return Ok(format!("{:#x}", rc.transaction_hash));
                }
                Err(e) => {
                    let msg = e.to_string();
                    last_err = format!("{label} send failed on {raw_url}: {msg}");
                    let non_retryable = msg.contains("revert")
                        || msg.contains("Not yet")
                        || msg.contains("Not owner")
                        || msg.contains("Already");
                    if non_retryable {
                        return Err(last_err);
                    }
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(900 * (attempt + 1) as u64)).await;
                    }
                }
            }
        }
    }
    Err(last_err)
}

async fn read_contract_owner(market_addr: Address) -> Option<Address> {
    for raw_url in rpc_urls() {
        let Ok(rpc_url) = raw_url.parse::<reqwest::Url>() else {
            continue;
        };
        let provider = ProviderBuilder::new().connect_http(rpc_url);
        if let Ok(owner_addr) = ILMSRMarket::new(market_addr, &provider).owner().call().await {
            return Some(owner_addr);
        }
    }
    None
}

/// Resolve an `LMSRMarket` directly (`PRIVATE_KEY` owner) or via `UMAResolverAdapter::adminResolve`
/// when ownership was transferred to the UMA resolver adapter.
pub async fn resolve_market_onchain(market_address: &str, outcome: bool) -> Result<String, String> {
    let market_addr: Address = market_address
        .trim()
        .parse()
        .map_err(|e| format!("Invalid market address {market_address}: {e}"))?;
    let uma_adapter: Option<Address> = std::env::var("UMA_ADAPTER_ADDRESS")
        .ok()
        .and_then(|s| s.trim().parse().ok());

    if let Some(adapter_addr) = uma_adapter
        && read_contract_owner(market_addr).await == Some(adapter_addr)
    {
        let calldata = IUMAAdapter::adminResolveCall {
            market: market_addr,
            outcome,
        }
        .abi_encode();
        return send_admin_tx(adapter_addr, Bytes::from(calldata), "UMA adminResolve").await;
    }

    let calldata = ILMSRMarket::resolveCall { _outcome: outcome }.abi_encode();
    match send_admin_tx(market_addr, Bytes::from(calldata), "LMSR resolve").await {
        Ok(tx) => Ok(tx),
        Err(err) if err.contains("Not owner") => {
            if let Some(adapter_addr) = uma_adapter {
                let adapter_call = IUMAAdapter::adminResolveCall {
                    market: market_addr,
                    outcome,
                }
                .abi_encode();
                send_admin_tx(adapter_addr, Bytes::from(adapter_call), "UMA adminResolve").await
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Treasury USDC transfer routed through `MEMO_CONTRACT` (used as fallback when Circle faucet returns 429).
pub async fn send_treasury_memo_transfer(
    to_address: &str,
    agent_key: &str,
    amount_usdc: f64,
) -> Result<String, String> {
    let to_addr: Address = to_address
        .trim()
        .parse()
        .map_err(|e| format!("Invalid recipient address {to_address}: {e}"))?;
    if !amount_usdc.is_finite() || amount_usdc <= 0.0 {
        return Err("Transfer amount must be positive".to_string());
    }
    let micro = (amount_usdc * 1_000_000.0).round() as u128;
    let usdc_addr: Address = USDC_ADDRESS.parse().expect("valid USDC address");
    let memo_contract: Address = MEMO_CONTRACT.parse().expect("valid MEMO contract");

    let inner = IERC20::transferCall {
        to: to_addr,
        amount: U256::from(micro),
    }
    .abi_encode();
    let memo_id = keccak256(format!("bankroll:{agent_key}").as_bytes());
    let memo_payload = json!({
        "kind": "bankroll",
        "agent": agent_key,
        "usdc": amount_usdc,
    })
    .to_string();
    let call = IMemoContract::memoCall {
        target: usdc_addr,
        data: Bytes::from(inner),
        memoId: memo_id,
        memoData: Bytes::from(memo_payload.into_bytes()),
    }
    .abi_encode();

    send_admin_tx(memo_contract, Bytes::from(call), "Treasury memo transfer").await
}

/// Fetch a single Gamma market by slug, trying `/markets?slug=` first (open/active)
/// and falling back to `/markets/slug/{slug}` (which still returns closed/archived Polymarket markets).
pub async fn fetch_gamma_market_by_slug(
    state: &AppState,
    slug: &str,
) -> Result<Option<Value>, String> {
    let list_res = fetch_gamma(state, &format!("/markets?slug={slug}")).await;
    if let Ok(Value::Array(arr)) = &list_res
        && let Some(first) = arr.first()
    {
        return Ok(Some(first.clone()));
    }
    match fetch_gamma(state, &format!("/markets/slug/{slug}")).await {
        Ok(Value::Object(obj)) if !obj.is_empty() => Ok(Some(Value::Object(obj))),
        Ok(Value::Array(arr)) => Ok(arr.into_iter().next()),
        Ok(_) => Ok(None),
        Err(e) if e.contains("404") => match list_res {
            Ok(_) => Ok(None),
            Err(le) if !le.contains("404") => Err(le),
            Err(_) => Ok(None),
        },
        Err(e) => Err(e),
    }
}

/// Parse RFC3339, Gamma space-separated UTC (`YYYY-MM-DD HH:MM:SS+00`), or plain `YYYY-MM-DD`.
pub(crate) fn parse_gamma_ts(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%#z",
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(s, fmt) {
            return Some(dt.timestamp());
        }
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(ndt.and_utc().timestamp());
        }
    }
    if s.len() == 10
        && let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        && let Some(ndt) = d.and_hms_opt(23, 59, 59)
    {
        return Some(ndt.and_utc().timestamp());
    }
    None
}

/// Returns `true` when `slug` embeds an event/fixture date (`-YYYY-MM-DD`) from 2024+
/// whose end-of-day UTC plus a 48h grace buffer has already elapsed.
pub fn slug_event_date_passed(slug: &str, now_sec: i64) -> bool {
    let parts: Vec<&str> = slug.split('-').collect();
    for w in parts.windows(3) {
        if w[0].len() == 4
            && w[1].len() == 2
            && w[2].len() == 2
            && let (Ok(y), Ok(m), Ok(d)) = (
                w[0].parse::<i32>(),
                w[1].parse::<u32>(),
                w[2].parse::<u32>(),
            )
            && (2024..=2035).contains(&y)
            && let Some(date) = chrono::NaiveDate::from_ymd_opt(y, m, d)
            && let Some(eod) = date.and_hms_opt(23, 59, 59)
            && eod.and_utc().timestamp() + 2 * 86_400 < now_sec
        {
            return true;
        }
    }
    false
}

/// Shared staleness guard for Polymarket Gamma feeds (catches closed/ended markets,
/// elapsed `endDate`/`gameStartTime`, and stale fixture dates left `closed=false` by Polymarket).
pub fn is_stale_gamma_market(m: &Value, slug: &str, now_sec: i64) -> bool {
    if m.get("ended").and_then(Value::as_bool) == Some(true)
        || m.get("closed").and_then(Value::as_bool) == Some(true)
        || m.get("resolved").and_then(Value::as_bool) == Some(true)
        || m.get("finishedTimestamp").is_some_and(|v| !v.is_null())
    {
        return true;
    }
    if let Some(end_raw) = m
        .get("endDate")
        .or_else(|| m.get("endDateIso"))
        .and_then(Value::as_str)
        && parse_gamma_ts(end_raw).is_some_and(|ts| ts <= now_sec)
    {
        return true;
    }
    if let Some(gs) = m.get("gameStartTime").and_then(Value::as_str)
        && parse_gamma_ts(gs).is_some_and(|ts| ts + 12 * 3600 < now_sec)
    {
        return true;
    }
    slug_event_date_passed(slug, now_sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_gamma_guard_catches_past_match_slugs_and_keeps_future() {
        // Simulated clock: 2026-12-07T14:00:00Z
        let now_sec = 1_796_652_000_i64;
        let stale_sports = json!({
            "closed": false,
            "endDate": "2026-12-21T00:00:00Z",
            "gameStartTime": "2026-10-16 15:00:00+00"
        });
        assert!(is_stale_gamma_market(
            &stale_sports,
            "spl-riy-hil-2026-10-16-exact-score-4-5",
            now_sec
        ));
        assert!(slug_event_date_passed(
            "enl-scu-fgr-2026-10-03-more-goals",
            now_sec
        ));
        let active_future = json!({
            "closed": false,
            "endDate": "2027-01-31T23:59:59Z"
        });
        assert!(!is_stale_gamma_market(
            &active_future,
            "btc-above-150k-2027-01-31",
            now_sec
        ));
    }
}
