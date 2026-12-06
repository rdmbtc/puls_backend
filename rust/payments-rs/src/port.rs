//! The Rust port of `lib/payments.js`.

#![forbid(unsafe_code)]

use crate::js;
use serde_json::{Map, Value, json};

const TAKE_RATE_PCT: f64 = 0.05;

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

/// Port of `splitTakeRate` (`lib/payments.js:34`).
pub fn split_take_rate(gross_usdc: Value) -> Result<Value, String> {
    let n = js_to_number(&gross_usdc);
    let gross = 0.0_f64.max(if n == 0.0 || n.is_nan() { 0.0 } else { n });
    let fee = js::math_round(gross * TAKE_RATE_PCT * 1_000_000.0) / 1_000_000.0;
    let net = js::math_round((gross - fee) * 1_000_000.0) / 1_000_000.0;
    Ok(json!({
        "netUsdc": js::number(net),
        "treasuryFeeUsdc": js::number(fee),
    }))
}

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

fn js_add(a: &Value, b: &Value) -> Value {
    if a.is_string() || b.is_string() {
        let sa = a
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| js::number_to_string(js_to_number(a)));
        let sb = b
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| js::number_to_string(js_to_number(b)));
        return Value::String(format!("{sa}{sb}"));
    }
    js::number(js_to_number(a) + js_to_number(b))
}

/// Port of `annotatePayment` (`lib/payments.js:116`).
pub fn annotate_payment(raw: Value, split: Value) -> Result<Value, String> {
    if split.is_null() || js::is_undefined(&split) {
        return Err("TypeError: Cannot read properties of null (reading 'netUsdc')".into());
    }
    let undef = js::undefined();
    let split_obj = split.as_object();
    let net_v = split_obj.and_then(|o| o.get("netUsdc")).unwrap_or(&undef);
    let fee_v = split_obj
        .and_then(|o| o.get("treasuryFeeUsdc"))
        .unwrap_or(&undef);

    let mut out = Map::new();
    if is_truthy(&raw) {
        if let Some(obj) = raw.as_object() {
            for (k, v) in obj {
                out.insert(k.clone(), v.clone());
            }
        } else if let Some(s) = raw.as_str() {
            for (i, ch) in s.chars().enumerate() {
                out.insert(i.to_string(), Value::String(ch.to_string()));
            }
        } else if let Some(arr) = raw.as_array() {
            for (i, v) in arr.iter().enumerate() {
                if !js::is_undefined(v) {
                    out.insert(i.to_string(), v.clone());
                }
            }
        }
    }

    out.insert("grossUsdc".into(), js_add(net_v, fee_v));
    out.insert("netUsdc".into(), net_v.clone());
    out.insert("treasuryFeeUsdc".into(), fee_v.clone());
    Ok(Value::Object(out))
}
