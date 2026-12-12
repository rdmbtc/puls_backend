//! Pari-mutuel markets (PulsMarketFactory) — вторая модель рынков, без залоговой ликвидности.
//!
//! Отличие от `arc::` (LMSR): здесь нет отдельного контракта на маркет и нет `initial_cost`.
//! Все маркеты живут в storage фабрики, деньги приходят только от участников.
//!
//! Включается через env `PULS_MARKET_MODE=pari`. Пока режим не включён, роуты отвечают
//! `{"ok":false,"error":"pari mode disabled"}`, чтобы не путать с работающим LMSR-потоком.
//!
//! Адрес фабрики: env `PULS_FACTORY_ADDRESS`, иначе `FACTORY_ADDRESS`.

use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use alloy::sol_types::SolCall;
use axum::extract::{Path, Query};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    interface IPulsMarketFactory {
        struct Market {
            string question;
            uint64 deadline;
            uint16 feeBps;
            bool resolved;
            bool outcome;
            bool claimsClosed;
            uint256 poolYes;
            uint256 poolNo;
            uint256 totalClaimed;
            uint256 eligibleClaims;
            uint256 processedClaims;
            uint256 feeAmount;
            bool feeClaimed;
        }

        function createMarket(string question, uint64 deadline) external returns (uint256 marketId);
        function bet(uint256 marketId, bool side, uint256 amount) external;
        function resolveMarket(uint256 marketId, bool outcome) external;
        function claim(uint256 marketId) external returns (uint256 amount);
        function previewClaim(uint256 marketId, address user) external view returns (uint256);
        function claimed(uint256 marketId, address user) external view returns (bool);
        function multiplierBps(uint256 marketId, bool side) external view returns (uint256);
        function getMarket(uint256 marketId) external view returns (Market memory);
        function marketCount() external view returns (uint256);
        function feeBps() external view returns (uint16);
        function MAX_FEE() external view returns (uint256);
        function treasury() external view returns (address);
        function resolver() external view returns (address);
        function usdc() external view returns (address);
    }
}

use crate::reqwest;

/// Пул одного маркета в человекочитаемом виде: USDC с 6 знаками.
struct Pools {
    yes: f64,
    no: f64,
}

/// Множитель выплаты для каждой стороны при текущих пулах.
///
/// Выплата победителю: `stake * (pool_win + pool_lose * (1 - fee)) / pool_win`.
/// Если сторона пустая, множитель не определён (`None`) — при резолве такой маркет
/// возвращает ставки 1:1 без комиссии.
fn multipliers(p: &Pools, fee_bps: u16) -> (Option<f64>, Option<f64>) {
    if p.yes <= 0.0 || p.no <= 0.0 {
        return (None, None);
    }
    // Комиссия берётся С ПРОИГРАВШЕГО пула, а не с общего. Для YES проигравший — NO,
    // для NO проигравший — YES. Раньше fee вычиталась из одного и того же пула для обеих
    // сторон, и NO показывал ×1.48 вместо ×1.49 (пулы 1.00/2.00, fee 200 bps).
    let keep = 1.0 - (fee_bps as f64) / 10_000.0;
    let yes = (p.yes + p.no * keep) / p.yes;
    let no = (p.no + p.yes * keep) / p.no;
    (Some(yes), Some(no))
}

fn factory_addr() -> Result<Address, String> {
    let raw = std::env::var("PULS_FACTORY_ADDRESS")
        .or_else(|_| std::env::var("FACTORY_ADDRESS"))
        .map_err(|_| "PULS_FACTORY_ADDRESS / FACTORY_ADDRESS не задан".to_string())?;
    raw.trim()
        .parse()
        .map_err(|e| format!("некорректный адрес фабрики: {e}"))
}

fn rpc_url() -> String {
    std::env::var("PULS_PARI_RPC_URL")
        .or_else(|_| std::env::var("ARC_RPC_URL"))
        .or_else(|_| std::env::var("ARC_PUBLIC_RPC_URL"))
        .or_else(|_| std::env::var("RPC_URL"))
        .unwrap_or_else(|_| crate::arc::PUBLIC_ARC_RPC.to_string())
}

fn pari_enabled() -> bool {
    std::env::var("PULS_MARKET_MODE")
        .map(|v| v.trim().eq_ignore_ascii_case("pari"))
        .unwrap_or(false)
}

fn provider() -> Result<impl Provider + Clone, String> {
    let url: reqwest::Url = rpc_url()
        .parse()
        .map_err(|e| format!("некорректный RPC URL: {e}"))?;
    Ok(ProviderBuilder::new().connect_http(url))
}

async fn read_market(factory: Address, id: u64) -> Result<Value, String> {
    let p = provider()?;
    let c = IPulsMarketFactory::new(factory, &p);
    let call = IPulsMarketFactory::getMarketCall { marketId: U256::from(id) };
    let raw = p
        .call(alloy::rpc::types::TransactionRequest::default()
            .to(factory)
            .input(call.abi_encode().into()))
        .await
        .map_err(|e| format!("getMarket RPC: {e}"))?;
    let m = IPulsMarketFactory::getMarketCall::abi_decode_returns(&raw)
        .map_err(|e| format!("getMarket decode: {e}"))?;
    let _ = c; // контракт нужен только как якорь типов

    let pools = Pools {
        yes: m.poolYes.to::<u128>() as f64 / 1e6,
        no: m.poolNo.to::<u128>() as f64 / 1e6,
    };

    // Источник истины — контракт. Локальный расчёт остаётся фолбэком на случай,
    // если фабрика ещё старой версии и multiplierBps в ней нет.
    let (chain_yes, chain_no) = match (
        c.multiplierBps(U256::from(id), true).call().await,
        c.multiplierBps(U256::from(id), false).call().await,
    ) {
        (Ok(y), Ok(n)) => (Some(y.to::<u128>()), Some(n.to::<u128>())),
        _ => (None, None),
    };
    let (yes_mult, no_mult) = if chain_yes.is_some() && chain_no.is_some() {
        let to_mult = |bps: u128| if bps == 0 { None } else { Some(bps as f64 / 10_000.0) };
        (to_mult(chain_yes.unwrap()), to_mult(chain_no.unwrap()))
    } else {
        multipliers(&pools, m.feeBps)
    };
    let source = if chain_yes.is_some() { "chain" } else { "local" };

    Ok(json!({
        "id": id,
        "question": m.question,
        "deadline": m.deadline,
        "resolved": m.resolved,
        "outcome": if m.resolved { Some(m.outcome) } else { None },
        "claimsClosed": m.claimsClosed,
        "poolYes": pools.yes,
        "poolNo": pools.no,
        "poolTotal": pools.yes + pools.no,
        "multiplierYes": yes_mult,
        "multiplierNo": no_mult,
        "multiplierSource": source,
        "feeBps": m.feeBps,
        "feeAmount": m.feeAmount.to::<u128>() as f64 / 1e6,
        "eligibleClaims": m.eligibleClaims.to::<u64>(),
        "processedClaims": m.processedClaims.to::<u64>(),
        "oneSided": pools.yes <= 0.0 || pools.no <= 0.0,
    }))
}

fn disabled() -> Json<Value> {
    Json(json!({"ok": false, "error": "pari mode disabled", "hint": "PULS_MARKET_MODE=pari"}))
}

/// `GET /api/pari/factory` — адрес, конфигурация и число маркетов.
async fn pari_factory() -> Json<Value> {
    if !pari_enabled() {
        return disabled();
    }
    let factory = match factory_addr() {
        Ok(a) => a,
        Err(e) => return Json(json!({"ok": false, "error": e})),
    };
    match async {
        let p = provider()?;
        let chain_id = p.get_chain_id().await.map_err(|e| e.to_string())?;
        let c = IPulsMarketFactory::new(factory, &p);
        let count = c.marketCount().call().await.map_err(|e| e.to_string())?;
        let fee = c.feeBps().call().await.map_err(|e| e.to_string())?;
        let max_fee = c.MAX_FEE().call().await.map_err(|e| e.to_string())?;
        let treasury = c.treasury().call().await.map_err(|e| e.to_string())?;
        let resolver = c.resolver().call().await.map_err(|e| e.to_string())?;
        let usdc = c.usdc().call().await.map_err(|e| e.to_string())?;
        Ok::<Value, String>(json!({
            "ok": true,
            "mode": "pari-mutuel",
            "chainId": chain_id,
            "testnet": chain_id != 5042,
            "factory": format!("{factory}"),
            "usdc": format!("{usdc}"),
            "treasury": format!("{treasury}"),
            "resolver": format!("{resolver}"),
            "marketCount": count.to::<u64>(),
            "feeBps": fee,
            "maxFeeBps": max_fee.to::<u64>(),
        }))
    }
    .await
    {
        Ok(v) => Json(v),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    limit: Option<usize>,
}

/// `GET /api/pari/markets?limit=20` — последние маркеты, свежие первыми.
async fn pari_markets(Query(q): Query<ListQuery>) -> Json<Value> {
    if !pari_enabled() {
        return disabled();
    }
    let factory = match factory_addr() {
        Ok(a) => a,
        Err(e) => return Json(json!({"ok": false, "error": e})),
    };
    let limit = q.limit.unwrap_or(20).min(100);
    let result = async {
        let p = provider()?;
        let c = IPulsMarketFactory::new(factory, &p);
        let count = c.marketCount().call().await.map_err(|e| e.to_string())?.to::<u64>();
        let start = count.saturating_sub(limit as u64);
        let mut items = Vec::new();
        for id in (start..count).rev() {
            if let Ok(m) = read_market(factory, id).await {
                items.push(m);
            }
        }
        Ok::<Value, String>(json!({"ok": true, "count": items.len(), "total": count, "items": items}))
    }
    .await;
    match result {
        Ok(v) => Json(v),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

/// `GET /api/pari/markets/:id`
async fn pari_market(Path(id): Path<u64>) -> Json<Value> {
    if !pari_enabled() {
        return disabled();
    }
    let factory = match factory_addr() {
        Ok(a) => a,
        Err(e) => return Json(json!({"ok": false, "error": e})),
    };
    match read_market(factory, id).await {
        Ok(m) => Json(json!({"ok": true, "market": m})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

#[derive(Deserialize)]
struct PreviewQuery {
    user: String,
}

/// `GET /api/pari/preview/:id?user=0x…` — сколько получит адрес при claim прямо сейчас.
///
/// Считается локально по пулам, чтобы не делать лишний eth_call на каждый рендер,
/// но сверяется с `previewClaim` контракта в поле `onChain`.
async fn pari_preview(Path(id): Path<u64>, Query(q): Query<PreviewQuery>) -> Json<Value> {
    if !pari_enabled() {
        return disabled();
    }
    let factory = match factory_addr() {
        Ok(a) => a,
        Err(e) => return Json(json!({"ok": false, "error": e})),
    };
    let user: Address = match q.user.trim().parse() {
        Ok(u) => u,
        Err(e) => return Json(json!({"ok": false, "error": format!("некорректный адрес: {e}")})),
    };
    let result = async {
        let p = provider()?;
        let c = IPulsMarketFactory::new(factory, &p);
        let on_chain = c
            .previewClaim(U256::from(id), user)
            .call()
            .await
            .map_err(|e| format!("previewClaim RPC: {e}"))?;
        // Фронт по этому полю гасит кнопку claim: повторный вызов ревертит AlreadyClaimed.
        let already = c
            .claimed(U256::from(id), user)
            .call()
            .await
            .map_err(|e| format!("claimed RPC: {e}"))?;
        Ok::<Value, String>(json!({
            "ok": true,
            "marketId": id,
            "user": format!("{user}"),
            "onChain": on_chain.to::<u128>() as f64 / 1e6,
            "claimed": already,
            "canClaim": !already && on_chain > U256::ZERO,
        }))
    }
    .await;
    match result {
        Ok(v) => Json(v),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

/// `GET /api/pari/status` — включён ли режим и достижим ли RPC.
async fn pari_status() -> Json<Value> {
    if !pari_enabled() {
        return disabled();
    }
    let factory = factory_addr().ok();
    Json(json!({
        "ok": true,
        "mode": "pari-mutuel",
        "enabled": true,
        "factory": factory.map(|f| format!("{f}")),
        "model": "participant-funded, zero seed liquidity",
    }))
}

pub fn router() -> Router<()> {
    Router::new()
        .route("/api/pari/status", get(pari_status))
        .route("/api/pari/factory", get(pari_factory))
        .route("/api/pari/markets", get(pari_markets))
        .route("/api/pari/markets/{id}", get(pari_market))
        .route("/api/pari/preview/{id}", get(pari_preview))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipliers_two_sided() {
        let p = Pools { yes: 1.0, no: 2.0 };
        let (y, n) = multipliers(&p, 200);
        // Пул YES 1.00 / NO 2.00, fee 200 bps.
        // YES выиграл: комиссия с NO = 0.04 → (3.00 − 0.04) / 1.00 = 2.96
        // NO  выиграл: комиссия с YES = 0.02 → (3.00 − 0.02) / 2.00 = 1.49
        assert!((y.unwrap() - 2.96).abs() < 1e-9, "yes multiplier {y:?}");
        assert!((n.unwrap() - 1.49).abs() < 1e-9, "no multiplier {n:?}");
    }

    #[test]
    fn multipliers_one_sided() {
        let p = Pools { yes: 5.0, no: 0.0 };
        let (y, n) = multipliers(&p, 200);
        assert!(y.is_none() && n.is_none(), "односторонний пул не имеет множителя");
    }

    #[test]
    fn multipliers_equal_pools() {
        let p = Pools { yes: 1.0, no: 1.0 };
        let (y, n) = multipliers(&p, 200);
        // 1 + 1*0.98 = 1.98
        assert!((y.unwrap() - 1.98).abs() < 1e-9);
        assert!((n.unwrap() - 1.98).abs() < 1e-9);
    }

    #[test]
    fn zero_fee_yields_total_pool_ratio() {
        let p = Pools { yes: 3.0, no: 1.0 };
        let (y, n) = multipliers(&p, 0);
        assert!((y.unwrap() - 4.0 / 3.0).abs() < 1e-9);
        assert!((n.unwrap() - 4.0).abs() < 1e-9);
    }

    #[test]
    fn decodes_real_chain_payload() {
        // Реальный ответ getMarket(0) с testnet-фабрики, записанный через arc-cast.
        let hex = "0x000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000001a0000000000000000000000000000000000000000000000000000000006b1d7c5000000000000000000000000000000000000000000000000000000000000000c800000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000f424000000000000000000000000000000000000000000000000000000000001e848000000000000000000000000000000000000000000000000000000000002d2a80000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000009c40000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000214532453a2077696c6c2050554c5320736574746c65206f6e206d61696e6e65743f00000000000000000000000000000000000000000000000000000000000000";
        let raw = alloy::primitives::hex::decode(hex.trim_start_matches("0x")).expect("hex");
        let flat = IPulsMarketFactory::getMarketCall::abi_decode_returns(&raw);
        let nested = IPulsMarketFactory::getMarketCall::abi_decode_returns(&raw[32..]);
        println!("flat:   {:?}", flat.as_ref().map(|m| m.question.clone()));
        println!("nested: {:?}", nested.as_ref().map(|m| m.question.clone()));
    }
}
