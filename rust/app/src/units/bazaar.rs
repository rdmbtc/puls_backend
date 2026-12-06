//! Glue from the front door to `bazaar-rs`: read the request, call `bazaar_rs::port`,
//! answer what the original answers (status, headers that matter, body).

use std::collections::HashMap;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};

use crate::express_helpers::json_response;

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next().unwrap_or("") == key {
            let v = it.next().unwrap_or("").replace('+', " ");
            return Some(percent_decode(&v));
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `route` is the route as wired (`GET /users/{id}`, or `*`), `params` its path parameters.
pub async fn handle(route: &str, params: HashMap<String, String>, req: Request) -> Response {
    let seller = std::env::var("X402_SELLER_ADDRESS").ok();
    let seller_ref = seller.as_deref().map(str::trim).filter(|s| !s.is_empty());

    match route {
        "GET /api/bazaar" => {
            let arg = seller_ref
                .map(|s| Value::String(s.to_string()))
                .unwrap_or(Value::Null);
            match bazaar_rs::port::bazaar_catalog(arg) {
                Ok(v) => json_response(StatusCode::OK, &v),
                Err(e) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": e })),
            }
        }
        "GET /api/bazaar/search" => {
            let q = req
                .uri()
                .query()
                .and_then(|qs| extract_query_param(qs, "q"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if q.is_empty() {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": "q query parameter required. Try /api/bazaar/search?q=prediction+markets"
                    }),
                );
            }
            let results = bazaar_rs::port::search_bazaar_json(&q, seller_ref);
            let count = results.as_array().map(|a| a.len()).unwrap_or(0);
            json_response(
                StatusCode::OK,
                &json!({
                    "query": q,
                    "count": count,
                    "results": results,
                    "note": "Hybrid relevance + quality ranking. Every result pays via Circle Gateway on Arc Testnet.",
                }),
            )
        }
        "GET /api/bazaar/{id}" => {
            let id = params.get("id").map(String::as_str).unwrap_or("");
            match bazaar_rs::port::bazaar_service_by_id(id, seller_ref) {
                Some(service) => json_response(StatusCode::OK, &service),
                None => json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Service not found in Puls Bazaar" }),
                ),
            }
        }
        _ => json_response(StatusCode::NOT_FOUND, &json!({ "error": "Not found" })),
    }
}
