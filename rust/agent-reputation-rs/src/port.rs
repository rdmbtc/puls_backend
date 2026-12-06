//! The Rust port of `lib/agent_reputation.js`.

#![forbid(unsafe_code)]

use crate::js;
use serde_json::{Value, json};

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

fn js_to_string(v: &Value) -> String {
    if js::is_undefined(v) {
        return "undefined".to_string();
    }
    if v.is_null() {
        return "null".to_string();
    }
    if let Some(n) = js::as_number(v) {
        return js::number_to_string(n);
    }
    match v {
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() || js::is_undefined(x) {
                    String::new()
                } else {
                    js_to_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
        _ => String::new(),
    }
}

/// Port of `scoreForDuel` (`lib/agent_reputation.js:63`).
pub fn score_for_duel(rater_won: Value) -> Result<Value, String> {
    Ok(json!(if is_truthy(&rater_won) { 90 } else { 40 }))
}

/// Port of `scoreForSignal` (`lib/agent_reputation.js:68`).
pub fn score_for_signal(confidence: Value) -> Result<Value, String> {
    let raw = js_to_number(&confidence);
    let pct = if raw.is_finite() {
        if raw <= 1.0 { raw * 100.0 } else { raw }
    } else {
        60.0
    };
    let clamped = 10.0_f64.max(95.0_f64.min(js::math_round(pct)));
    Ok(js::number(clamped))
}

/// Port of `reviewKey` (`lib/agent_reputation.js:77`).
pub fn review_key(rater_key: Value, target_user_id: Value, ref_id: Value) -> Result<Value, String> {
    Ok(Value::String(format!(
        "{}|{}|{}",
        js_to_string(&rater_key).to_lowercase(),
        js_to_string(&target_user_id),
        js_to_string(&ref_id)
    )))
}

/// Port of `candidateUserIds` (`lib/agent_reputation.js:92`).
pub fn candidate_user_ids(key: Value) -> Result<Value, String> {
    let k = js_to_string(&key);
    Ok(json!([format!("agent_swarm_{k}"), format!("agent_{k}")]))
}

#[derive(Clone)]
struct RepEntry {
    agent: String,
    reviews_given: u64,
    reviews_received: u64,
    scores: Vec<f64>,
}

fn aggregate_entries(rows: &Value) -> Result<Vec<RepEntry>, String> {
    let iter_rows: Vec<Value> = if !is_truthy(rows) {
        Vec::new()
    } else if let Some(arr) = rows.as_array() {
        arr.clone()
    } else if let Some(s) = rows.as_str() {
        s.chars().map(|c| Value::String(c.to_string())).collect()
    } else {
        return Err("TypeError: rows is not iterable".to_string());
    };

    let mut entries: Vec<RepEntry> = Vec::new();
    let ensure = |entries: &mut Vec<RepEntry>, id: &str| -> usize {
        if let Some(pos) = entries.iter().position(|e| e.agent == id) {
            pos
        } else {
            entries.push(RepEntry {
                agent: id.to_string(),
                reviews_given: 0,
                reviews_received: 0,
                scores: Vec::new(),
            });
            entries.len() - 1
        }
    };

    for row in iter_rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let msg_str = match obj.get("message") {
            Some(v) if is_truthy(v) => js_to_string(v),
            _ => "{}".to_string(),
        };
        let Ok(m_val) = serde_json::from_str::<Value>(&msg_str) else {
            continue;
        };
        let Some(m) = m_val.as_object() else {
            continue;
        };

        let rater_key = m.get("raterKey").filter(|v| is_truthy(v));
        let target_id = m.get("targetUserId").filter(|v| is_truthy(v));
        let skipped = m.get("skipped").filter(|v| is_truthy(v));
        if target_id.is_none() && skipped.is_none() {
            continue;
        }

        let rater_id = if let Some(rk) = rater_key {
            format!("agent_swarm_{}", js_to_string(rk))
        } else {
            let prefix = obj
                .get("title")
                .filter(|v| !v.is_null() && !js::is_undefined(v))
                .map(|v| {
                    let s = js_to_string(v);
                    s.split('|').next().unwrap_or("").to_string()
                })
                .unwrap_or_else(|| "undefined".to_string());
            format!("agent_stack_{prefix}")
        };

        if m.get("txHash").is_some_and(is_truthy) {
            if rater_key.is_some() {
                let idx = ensure(&mut entries, &rater_id);
                entries[idx].reviews_given += 1;
            }
            if let Some(tid) = target_id {
                let idx = ensure(&mut entries, &js_to_string(tid));
                entries[idx].reviews_received += 1;
                if let Some(sc) = m.get("score") {
                    let num = js_to_number(sc);
                    if num.is_finite() {
                        entries[idx].scores.push(num);
                    }
                }
            }
        }
    }
    Ok(entries)
}

fn entry_to_json(e: &RepEntry) -> Value {
    let avg = if e.scores.is_empty() {
        Value::Null
    } else {
        let sum: f64 = e.scores.iter().sum();
        let mean = sum / (e.scores.len() as f64);
        let rounded = js::math_round(mean * 10.0) / 10.0;
        js::number(rounded)
    };
    json!({
        "agent": e.agent,
        "reviewsGiven": e.reviews_given,
        "reviewsReceived": e.reviews_received,
        "avgScore": avg,
    })
}

/// Port of `reputationsToList` (`lib/agent_reputation.js:146`).
pub fn reputations_to_list(rows: Value) -> Result<Value, String> {
    let mut entries = aggregate_entries(&rows)?;
    js::sort(&mut entries, |a, b| {
        let tb = (b.reviews_given + b.reviews_received) as f64;
        let ta = (a.reviews_given + a.reviews_received) as f64;
        tb - ta
    });
    Ok(Value::Array(entries.iter().map(entry_to_json).collect()))
}
