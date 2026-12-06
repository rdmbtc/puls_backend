//! The Rust port of `lib/bazaar.js`.

#![forbid(unsafe_code)]

use crate::js;
use serde_json::{Value, json};

const ARC_TESTNET_NETWORK: &str = "eip155:5042002";
const ARC_TESTNET_USDC: &str = "0x3600000000000000000000000000000000000000";
const GATEWAY_WALLET: &str = "0x0077777d7EBA4688BDeF3E311b846F25870A19B9";

struct ServiceDef {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    endpoint: &'static str,
    cost_usdc: f64,
    amount_micro: &'static str,
    category: &'static str,
    data_type: &'static str,
    ttl_seconds: u64,
    calls: u64,
    payers: u64,
}

const CATALOG: &[ServiceDef] = &[
    ServiceDef {
        id: "puls-lepton",
        name: "Puls Lepton Oracle",
        description: "Ask the Puls agent swarm any question — one lepton ($0.000001), one sharp falsifiable forecast with confidence and sources, settled on Arc in under 500ms.",
        endpoint: "https://api.pulsmarket.tech/api/lepton/ask",
        cost_usdc: 0.000001,
        amount_micro: "1",
        category: "ai_forecasting",
        data_type: "swarm_consensus",
        ttl_seconds: 60,
        calls: 12,
        payers: 2,
    },
    ServiceDef {
        id: "puls-market-snapshot",
        name: "Puls Market Snapshot",
        description: "Live prediction-market feed: prices, volume, liquidity and deadlines for the top Polymarket-style markets, in compact LLM-ready JSON. $0.01 per snapshot.",
        endpoint: "https://api.pulsmarket.tech/api/x402/markets",
        cost_usdc: 0.01,
        amount_micro: "10000",
        category: "prediction_markets",
        data_type: "market_snapshot",
        ttl_seconds: 30,
        calls: 4,
        payers: 2,
    },
    ServiceDef {
        id: "puls-alpha-sample",
        name: "Puls Alpha Signal",
        description: "Premium house forecast with stance, confidence, thesis and edge — the flagship creator-loop signal at $0.001.",
        endpoint: "https://api.pulsmarket.tech/api/alpha/sample",
        cost_usdc: 0.001,
        amount_micro: "1000",
        category: "signals",
        data_type: "alpha_forecast",
        ttl_seconds: 300,
        calls: 5,
        payers: 1,
    },
    ServiceDef {
        id: "puls-director",
        name: "Puls Finance Director",
        description: "A structured, risk-managed prediction portfolio sized to your balance — the highest-tier agent product.",
        endpoint: "https://api.pulsmarket.tech/api/agent/director",
        cost_usdc: 0.5,
        amount_micro: "500000",
        category: "ai_finance",
        data_type: "portfolio_plan",
        ttl_seconds: 600,
        calls: 0,
        payers: 0,
    },
];

fn is_truthy(v: &Value) -> bool {
    if v.is_null() || js::is_undefined(v) {
        return false;
    }
    if let Some(n) = js::as_number(v) {
        return n != 0.0 && !n.is_nan();
    }
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
        _ => false,
    }
}

fn requirements_for(s: &ServiceDef, pay_to: &Value) -> Value {
    json!({
        "scheme": "exact",
        "network": ARC_TESTNET_NETWORK,
        "asset": ARC_TESTNET_USDC,
        "amount": s.amount_micro,
        "payTo": pay_to,
        "maxTimeoutSeconds": 691200,
        "extra": {
            "name": "GatewayWalletBatched",
            "version": "1",
            "verifyingContract": GATEWAY_WALLET,
        }
    })
}

fn service_json(s: &ServiceDef, pay_to: &Value) -> Value {
    json!({
        "id": s.id,
        "name": s.name,
        "description": s.description,
        "endpoint": s.endpoint,
        "costUsdc": s.cost_usdc,
        "category": s.category,
        "dataType": s.data_type,
        "ttlSeconds": s.ttl_seconds,
        "quality": {
            "l30DaysTotalCalls": s.calls,
            "l30DaysUniquePayers": s.payers,
        },
        "requirements": requirements_for(s, pay_to),
    })
}

/// Port of `bazaarCatalog` (`lib/bazaar.js:125`).
pub fn bazaar_catalog(seller_address: Value) -> Result<Value, String> {
    let seller = if is_truthy(&seller_address) {
        seller_address
    } else {
        Value::Null
    };
    let services: Vec<Value> = CATALOG.iter().map(|s| service_json(s, &seller)).collect();
    Ok(json!({
        "registry": "Puls Bazaar",
        "network": ARC_TESTNET_NETWORK,
        "asset": ARC_TESTNET_USDC,
        "gatewayWallet": GATEWAY_WALLET,
        "sellerAddress": seller,
        "count": CATALOG.len(),
        "services": services,
    }))
}

pub fn search_bazaar_json(query: &str, seller_address: Option<&str>) -> Value {
    let q = query.to_lowercase().trim().to_string();
    let seller = seller_address
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    if q.is_empty() {
        return json!([]);
    }

    let keywords: Vec<String> = q
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|k| k.len() >= 3)
        .map(str::to_string)
        .collect();

    let mut scored: Vec<(i64, Value)> = Vec::new();
    for s in CATALOG {
        let haystack = format!(
            "{} {} {} {}",
            s.name, s.description, s.category, s.data_type
        )
        .to_lowercase();
        let name_lower = s.name.to_lowercase();
        let mut score: f64 = 0.0;
        for kw in &keywords {
            if haystack.contains(kw.as_str()) {
                score += if name_lower.contains(kw.as_str()) {
                    30.0
                } else {
                    15.0
                };
            }
        }
        if score == 0.0 && q.len() > 3 && haystack.contains(&q) {
            score += 10.0;
        }
        let calls = if s.calls == 0 { 1.0 } else { s.calls as f64 };
        let payers = if s.payers == 0 { 1.0 } else { s.payers as f64 };
        score += calls.log10() * 2.0 + payers.log10() * 3.0;
        if score >= 10.0 {
            let score_int = score.round() as i64;
            let obj = json!({
                "id": s.id,
                "name": s.name,
                "description": s.description,
                "endpoint": s.endpoint,
                "costUsdc": s.cost_usdc,
                "category": s.category,
                "dataType": s.data_type,
                "ttlSeconds": s.ttl_seconds,
                "quality": {
                    "l30DaysTotalCalls": s.calls,
                    "l30DaysUniquePayers": s.payers,
                },
                "score": score_int,
                "searchMethod": "hybrid",
                "requirements": requirements_for(s, &seller),
            });
            scored.push((score_int, obj));
        }
    }
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    Value::Array(scored.into_iter().map(|(_, v)| v).collect())
}

pub fn bazaar_service_by_id(id: &str, seller_address: Option<&str>) -> Option<Value> {
    let seller = seller_address
        .filter(|s| !s.is_empty())
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    let s = CATALOG.iter().find(|s| s.id == id)?;
    let mut obj = service_json(s, &seller);
    if let Some(map) = obj.as_object_mut() {
        map.insert(
            "payExample".into(),
            json!(format!("circle services pay \"{}\"", s.endpoint)),
        );
    }
    Some(obj)
}
