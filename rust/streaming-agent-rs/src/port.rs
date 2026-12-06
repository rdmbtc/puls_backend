//! The Rust port of `lib/streaming_agent.js`.

#![forbid(unsafe_code)]

use crate::js;
use serde_json::{Value, json};

const WORTH_THRESHOLD: f64 = 0.32;
const RISK_FRAC: f64 = 0.03;
const HORIZON_SEC: f64 = 60.0;
const MIN_RATE: f64 = 0.0002;
const MAX_RATE: f64 = 0.005;
const MAX_BUDGET: f64 = 0.10;
const HALF_LIFE_SEC: f64 = 18.0;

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
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Value::Array(a) => {
            if a.is_empty() {
                0.0
            } else if a.len() == 1 {
                js_to_number(&a[0])
            } else {
                f64::NAN
            }
        }
        _ => f64::NAN,
    }
}

fn num_or_zero(v: &Value) -> f64 {
    let n = js_to_number(v);
    if n == 0.0 || n.is_nan() { 0.0 } else { n }
}

fn prop<'a>(obj: Option<&'a serde_json::Map<String, Value>>, key: &str) -> Option<&'a Value> {
    obj.and_then(|m| m.get(key))
        .filter(|v| !js::is_undefined(v))
}

fn to_fixed(x: f64, decimals: usize) -> String {
    if !x.is_finite() || x.abs() >= 1e21 {
        return js::number_to_string(x);
    }
    let factor = 10_f64.powi(decimals as i32);
    let scaled = x * factor;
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
    let val = rounded / factor;
    if val == 0.0 {
        format!("{:.*}", decimals, 0.0)
    } else {
        format!("{:.*}", decimals, val)
    }
}

/// Port of `decideStream` (`lib/streaming_agent.js:47`).
pub fn decide_stream(arg0: Value) -> Result<Value, String> {
    if arg0.is_null() || js::is_undefined(&arg0) {
        return Err("TypeError: Cannot destructure property 'bankrollUsdc' of 'undefined' as it is undefined.".into());
    }
    let obj = arg0.as_object();
    let undef = js::undefined();
    let conv = 0.0_f64.max(1.0_f64.min(num_or_zero(prop(obj, "conviction").unwrap_or(&undef))));
    let bankroll = 0.0_f64.max(num_or_zero(prop(obj, "bankrollUsdc").unwrap_or(&undef)));
    let max_rate = prop(obj, "maxRate").map(js_to_number).unwrap_or(MAX_RATE);
    let min_rate = prop(obj, "minRate").map(js_to_number).unwrap_or(MIN_RATE);
    let risk_frac = prop(obj, "riskFrac").map(js_to_number).unwrap_or(RISK_FRAC);
    let horizon_sec = prop(obj, "horizonSec")
        .map(js_to_number)
        .unwrap_or(HORIZON_SEC);
    let max_budget = prop(obj, "maxBudgetUsdc")
        .map(js_to_number)
        .unwrap_or(MAX_BUDGET);
    let worth_threshold = prop(obj, "worthThreshold")
        .map(js_to_number)
        .unwrap_or(WORTH_THRESHOLD);

    let worth_it = conv >= worth_threshold && bankroll > min_rate * 5.0;
    let mut rate = (bankroll * risk_frac * conv) / horizon_sec;
    rate = min_rate.max(max_rate.min(rate));
    rate = js::math_round(rate * 1e6) / 1e6;

    let max_seconds = js::math_round(horizon_sec * (0.3 + 0.7 * conv));
    let mut cap_usdc = max_budget.min(bankroll * 0.5).min(rate * max_seconds);
    cap_usdc = (rate * 3.0).max(js::math_round(cap_usdc * 1e6) / 1e6);

    let reasoning = if worth_it {
        format!(
            "conviction {}% x bankroll ${} -> rent at ${}/s, attention ~{}s, cap ${}",
            to_fixed(conv * 100.0, 0),
            to_fixed(bankroll, 2),
            js::number_to_string(rate),
            js::number_to_string(max_seconds),
            to_fixed(cap_usdc, 4),
        )
    } else {
        format!(
            "conviction {}% below {}% — not worth paying per second now",
            to_fixed(conv * 100.0, 0),
            to_fixed(worth_threshold * 100.0, 0),
        )
    };

    Ok(json!({
        "worthIt": worth_it,
        "ratePerSecUsdc": js::number(rate),
        "maxSeconds": js::number(max_seconds),
        "capUsdc": js::number(cap_usdc),
        "reasoning": reasoning,
    }))
}

/// Port of `decideContinue` (`lib/streaming_agent.js:80`).
pub fn decide_continue(arg0: Value) -> Result<Value, String> {
    if arg0.is_null() || js::is_undefined(&arg0) {
        return Err("TypeError: Cannot destructure property 'elapsedSec' of 'undefined' as it is undefined.".into());
    }
    let obj = arg0.as_object();
    let undef = js::undefined();
    let conv = 0.0_f64.max(1.0_f64.min(num_or_zero(prop(obj, "conviction").unwrap_or(&undef))));
    let rate = 0.0_f64.max(num_or_zero(prop(obj, "ratePerSecUsdc").unwrap_or(&undef)));
    let elapsed = 0.0_f64.max(num_or_zero(prop(obj, "elapsedSec").unwrap_or(&undef)));
    let half_life = prop(obj, "halfLifeSec")
        .map(js_to_number)
        .unwrap_or(HALF_LIFE_SEC);

    let initial_value = rate * (1.0 + 3.0 * conv);
    let marginal = initial_value * (-elapsed / half_life).exp();
    let keep = marginal >= rate;

    Ok(json!({
        "keep": keep,
        "marginalValuePerSec": js::number(js::math_round(marginal * 1e6) / 1e6),
        "reason": if keep {
            "next second still +EV"
        } else {
            "marginal value fell below the per-second price — value extracted"
        },
    }))
}
