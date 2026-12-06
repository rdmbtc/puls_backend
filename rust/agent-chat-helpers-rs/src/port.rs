//! The Rust port of `lib/agent_chat_helpers.js`.

#![forbid(unsafe_code)]

use crate::js;
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

const POSITIONAL_TOKENS: &[&str] = &[
    "top", "best", "first", "1st", "1", "biggest", "hottest", "leading", "main", "popular", "any",
    "default",
];

fn filler_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(the|a|an|one|ones|market|markets|prediction|predictions|pick|item|items|please|kindly|buy|get|grab|trade|me|you|for|of|number|no|nr|most|signal|signals|forecast|forecasts|alpha)\b").expect("valid regex")
    })
}

fn non_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-z0-9# ]").expect("valid regex"))
}

fn hash_one_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"#\s*1").expect("valid regex"))
}

fn js_to_string(v: &Value) -> String {
    if v.is_null() || js::is_undefined(v) {
        return String::new();
    }
    if let Some(n) = js::as_number(v) {
        return js::number_to_string(n);
    }
    match v {
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .map(|i| {
                if i.is_null() || js::is_undefined(i) {
                    String::new()
                } else {
                    js_to_string(i)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
        _ => String::new(),
    }
}

fn norm(v: &Value) -> String {
    js_to_string(v).to_lowercase().trim().to_string()
}

fn is_positional(s: &str) -> bool {
    let a = filler_re().replace_all(s, " ");
    let b = non_token_re().replace_all(&a, " ");
    let c = hash_one_re().replace_all(&b, "1");
    let tokens: Vec<&str> = c.split_whitespace().collect();
    !tokens.is_empty() && tokens.iter().all(|w| POSITIONAL_TOKENS.contains(w))
}

/// Port of `resolvePositionalMarket` (`lib/agent_chat_helpers.js:68`).
pub fn resolve_positional_market(
    r#ref: Value,
    message: Value,
    feed: Value,
) -> Result<Value, String> {
    let Some(arr) = feed.as_array() else {
        return Ok(Value::Null);
    };
    if arr.is_empty() {
        return Ok(Value::Null);
    }
    let r = norm(&r#ref);
    if (!r.is_empty() && is_positional(&r)) || (r.is_empty() && is_positional(&norm(&message))) {
        return Ok(arr[0].clone());
    }
    Ok(Value::Null)
}

/// Port of `resolvePositionalSignal` (`lib/agent_chat_helpers.js:87`).
pub fn resolve_positional_signal(r#ref: Value, message: Value) -> Result<Value, String> {
    let r = norm(&r#ref);
    if (!r.is_empty() && is_positional(&r)) || (r.is_empty() && is_positional(&norm(&message))) {
        return Ok(Value::String("top".to_string()));
    }
    Ok(Value::String(r))
}
