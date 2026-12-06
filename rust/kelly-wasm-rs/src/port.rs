//! The Rust port of `lib/kelly.js`.

#![forbid(unsafe_code)]

use crate::js;
use serde_json::{Value, json};

fn js_to_number(v: &Value) -> f64 {
    if js::is_undefined(v) {
        return f64::NAN;
    }
    if let Some(n) = js::as_number(v) {
        return n;
    }
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                0.0
            } else if trimmed == "Infinity" || trimmed == "+Infinity" {
                f64::INFINITY
            } else if trimmed == "-Infinity" {
                f64::NEG_INFINITY
            } else {
                trimmed.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                0.0
            } else if arr.len() == 1 {
                js_to_number(&arr[0])
            } else {
                f64::NAN
            }
        }
        _ => f64::NAN,
    }
}

fn js_num_or(v: &Value, default_val: f64) -> f64 {
    let n = js_to_number(v);
    if n == 0.0 || n.is_nan() {
        default_val
    } else {
        n
    }
}

fn prop<'a>(obj: Option<&'a serde_json::Map<String, Value>>, key: &str) -> Option<&'a Value> {
    obj.and_then(|m| m.get(key))
        .filter(|v| !js::is_undefined(v))
}

fn js_round_to_1_decimal_str(x: f64) -> String {
    if !x.is_finite() {
        return js::number_to_string(x);
    }
    if x.abs() >= 1e21 {
        return js::number_to_string(x);
    }
    let scaled = x * 10.0;
    let rounded = if scaled >= 0.0 {
        if scaled - scaled.floor() >= 0.5 {
            scaled.floor() + 1.0
        } else {
            scaled.floor()
        }
    } else if scaled.ceil() - scaled >= 0.5 {
        scaled.ceil() - 1.0
    } else {
        scaled.ceil()
    };
    let val = rounded / 10.0;
    if val == 0.0 {
        "0.0".to_string()
    } else {
        format!("{val:.1}")
    }
}

/// Port of `computeKellySize` (`lib/kelly.js:22`).
pub fn compute_kelly_size(arg0: Value) -> Result<Value, String> {
    if arg0.is_null() || js::is_undefined(&arg0) {
        return Err(
            "TypeError: Cannot destructure property 'confidence' of 'undefined' as it is undefined."
                .into(),
        );
    }

    let obj = arg0.as_object();
    let undef = js::undefined();

    let confidence_v = prop(obj, "confidence").unwrap_or(&undef);
    let market_price_v = prop(obj, "marketPrice").unwrap_or(&undef);
    let side_is_yes = match prop(obj, "side") {
        None => true, // default = 'YES'
        Some(Value::String(s)) => s == "YES",
        Some(_) => false,
    };
    let bankroll_usdc = prop(obj, "bankrollUsdc").map(js_to_number).unwrap_or(10.0);
    let fractional_multiplier = prop(obj, "fractionalMultiplier")
        .map(js_to_number)
        .unwrap_or(0.5);
    let max_fraction = prop(obj, "maxFraction").map(js_to_number).unwrap_or(0.08);
    let min_bet = prop(obj, "minBet").map(js_to_number).unwrap_or(0.05);
    let max_bet = prop(obj, "maxBet").map(js_to_number).unwrap_or(10.0);

    let p = 0.01_f64.max(0.99_f64.min(js_num_or(confidence_v, 0.5)));
    #[allow(non_snake_case)]
    let P = 0.01_f64.max(0.99_f64.min(js_num_or(market_price_v, 0.5)));
    let bankroll_raw = if bankroll_usdc == 0.0 || bankroll_usdc.is_nan() {
        0.0
    } else {
        bankroll_usdc
    };
    let bankroll = 0.0_f64.max(bankroll_raw);

    if bankroll <= min_bet {
        return Ok(json!({
            "shouldTrade": false,
            "amountUsdc": 0,
            "kellyFraction": 0,
            "edgePct": 0,
            "reason": "Insufficient bankroll for minimum bet",
        }));
    }

    let (edge, full_kelly) = if side_is_yes {
        let edge = p - P;
        if edge <= 0.01 {
            return Ok(json!({
                "shouldTrade": false,
                "amountUsdc": 0,
                "kellyFraction": 0,
                "edgePct": js::number(js::math_round(edge * 1000.0) / 10.0),
                "reason": "Negative or negligible expected value for YES (p <= P)",
            }));
        }
        (edge, (p - P) / (1.0 - P))
    } else {
        let prob_no = 1.0 - p;
        let price_no = 1.0 - P;
        let edge = prob_no - price_no;
        if edge <= 0.01 {
            return Ok(json!({
                "shouldTrade": false,
                "amountUsdc": 0,
                "kellyFraction": 0,
                "edgePct": js::number(js::math_round(edge * 1000.0) / 10.0),
                "reason": "Negative or negligible expected value for NO (q <= Q)",
            }));
        }
        (edge, (P - p) / P)
    };

    let adj_fraction = (full_kelly * fractional_multiplier).min(max_fraction);
    if adj_fraction <= 0.0 {
        return Ok(json!({
            "shouldTrade": false,
            "amountUsdc": 0,
            "kellyFraction": 0,
            "edgePct": js::number(js::math_round(edge * 1000.0) / 10.0),
            "reason": "Calculated Kelly fraction is zero",
        }));
    }

    let mut amount = bankroll * adj_fraction;
    amount = min_bet.max(amount.min(max_bet));
    amount = js::math_round(amount * 100.0) / 100.0;

    let amount_str = js::number_to_string(amount);
    let edge_pct_str = js_round_to_1_decimal_str(edge * 100.0);
    let frac_pct_str = js_round_to_1_decimal_str(adj_fraction * 100.0);

    Ok(json!({
        "shouldTrade": true,
        "amountUsdc": js::number(amount),
        "kellyFraction": js::number(js::math_round(adj_fraction * 1000.0) / 1000.0),
        "edgePct": js::number(js::math_round(edge * 1000.0) / 10.0),
        "reason": format!("Positive EV: +{edge_pct_str}% edge -> sized at {amount_str} USDC ({frac_pct_str}% bankroll)"),
    }))
}
