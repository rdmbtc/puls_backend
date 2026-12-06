use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

use crate::reqwest;
use crate::state::AppState;

const JINA_READER: &str = "https://r.jina.ai/";
const DDG_LITE: &str = "https://lite.duckduckgo.com/lite/";
const CMC_URL: &str = "https://pro-api.coinmarketcap.com/v1/cryptocurrency/quotes/latest";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResearchSource {
    pub title: String,
    pub url: String,
    pub source: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResearchResult {
    pub brief: String,
    pub sources: Vec<ResearchSource>,
}

#[derive(Clone, Debug)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
    source: String,
    raw_content: Option<String>,
    published_date: Option<String>,
}

fn research_enabled() -> bool {
    !std::env::var("AGENT_RESEARCH_ENABLED")
        .unwrap_or_else(|_| "true".into())
        .trim()
        .eq_ignore_ascii_case("false")
}

fn research_timeout() -> Duration {
    let ms = std::env::var("AGENT_RESEARCH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n >= 500)
        .unwrap_or(15_000);
    Duration::from_millis(ms)
}

/// Port of `lib/agent_research.js` `cleanMarketQuestionForSearch`.
pub fn clean_market_question_for_search(question: &str) -> String {
    let trimmed = question.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    let prefix_re = PREFIX_RE.get_or_init(|| {
        Regex::new(r"(?i)^(will|is|does|can|who will|which|what)\s+(the\s+)?")
            .expect("valid prefix")
    });
    static SUFFIX_RE: OnceLock<Regex> = OnceLock::new();
    let suffix_re = SUFFIX_RE.get_or_init(|| {
        Regex::new(r"(?i)\s+(before|by|on|prior to|after|in)\s+(the\s+end\s+of\s+)?(january|february|march|april|may|june|july|august|september|october|november|december|\d{1,2}(?:st|nd|rd|th)?|\d{4})\b.*$").expect("valid suffix")
    });
    static TRAIL_RE: OnceLock<Regex> = OnceLock::new();
    let trail_re = TRAIL_RE.get_or_init(|| Regex::new(r#"[?.,!;:\"]+$"#).expect("valid trail"));

    let q1 = prefix_re.replace(trimmed, "");
    let q2 = suffix_re.replace(&q1, "");
    let q3 = trail_re.replace(q2.trim(), "").trim().to_string();
    if q3.len() < 4 {
        trimmed.replace(['?', '"'], "").trim().to_string()
    } else {
        q3
    }
}

/// Port of `lib/crypto_oracle.js` `extractCryptoSymbols`.
pub fn extract_crypto_symbols(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    static SYM_RE: OnceLock<Regex> = OnceLock::new();
    let sym_re = SYM_RE.get_or_init(|| Regex::new(r"\$([a-zA-Z]{2,10})\b").expect("valid sym"));
    let mut out = Vec::new();
    for cap in sym_re.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let sym = m.as_str().to_ascii_uppercase();
            if !out.contains(&sym) {
                out.push(sym);
            }
        }
    }
    out
}

/// Port of `lib/crypto_oracle.js` `fetchCryptoPrices`.
pub async fn fetch_crypto_prices(state: &AppState, symbols: &[String]) -> Option<Value> {
    let api_key = std::env::var("CMC_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if api_key.is_empty() || symbols.is_empty() {
        return None;
    }
    let sym_str = symbols.join(",");
    let url = format!("{CMC_URL}?symbol={sym_str}");
    let resp = state
        .http
        .get(&url)
        .timeout(Duration::from_secs(8))
        .header("X-CMC_PRO_API_KEY", api_key)
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data = resp.json::<Value>().await.ok()?;
    let data_map = data.get("data")?.as_object()?;
    let mut prices = serde_json::Map::new();
    for sym in symbols {
        let up = sym.to_ascii_uppercase();
        if let Some(quote) = data_map
            .get(&up)
            .and_then(|c| c.get("quote"))
            .and_then(|q| q.get("USD"))
        {
            prices.insert(
                up,
                json!({
                    "price": quote.get("price").and_then(Value::as_f64).unwrap_or(0.0),
                    "percentChange24h": quote.get("percent_change_24h").and_then(Value::as_f64).unwrap_or(0.0),
                    "volume24h": quote.get("volume_24h").and_then(Value::as_f64).unwrap_or(0.0),
                }),
            );
        }
    }
    if prices.is_empty() {
        None
    } else {
        Some(Value::Object(prices))
    }
}

fn hostname_from_url(raw: &str) -> String {
    reqwest::Url::parse(raw)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_start_matches("www.").to_string())
        })
        .unwrap_or_default()
}

fn parse_ddg_markdown(md: &str, limit: usize) -> Vec<SearchHit> {
    static ITEM_RE: OnceLock<Regex> = OnceLock::new();
    let item_re = ITEM_RE
        .get_or_init(|| Regex::new(r"\d+\.\s*\[([^\]]+)\]\((https?://[^\)]+)\)").expect("ddg"));
    static NEXT_RE: OnceLock<Regex> = OnceLock::new();
    let next_re = NEXT_RE.get_or_init(|| Regex::new(r"\n\d+\.\s*\[").expect("next"));

    let mut out = Vec::new();
    for cap in item_re.captures_iter(md) {
        if out.len() >= limit {
            break;
        }
        let Some(full) = cap.get(0) else { continue };
        let title = cap
            .get(1)
            .map(|m| m.as_str().replace("**", "").trim().to_string())
            .unwrap_or_default();
        let mut url = cap
            .get(2)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        if let Some(idx) = url.find("uddg=") {
            let encoded = &url[idx + 5..];
            let end = encoded.find('&').unwrap_or(encoded.len());
            url = urlencoding_decode(&encoded[..end]);
        }
        if url.contains("duckduckgo.com/y.js") || url.contains("duckduckgo.com/l/") {
            continue;
        }
        let after_start = full.end();
        let after_end = md
            .char_indices()
            .nth(after_start + 600)
            .map(|(i, _)| i)
            .unwrap_or(md.len())
            .min(md.len());
        let slice = &md[after_start.min(md.len())..after_end.max(after_start.min(md.len()))];
        let block = if let Some(m) = next_re.find(slice) {
            &slice[..m.start()]
        } else {
            slice
        };
        let snippet: String = block
            .replace("**", "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(280)
            .collect();
        let source = hostname_from_url(&url);
        out.push(SearchHit {
            title,
            url,
            snippet,
            source,
            raw_content: None,
            published_date: None,
        });
    }
    out
}

fn urlencoding_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        } else if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

async fn web_search(
    state: &AppState,
    query: &str,
    limit: usize,
) -> (Vec<SearchHit>, &'static str, Option<String>) {
    if !research_enabled() || query.trim().is_empty() {
        return (Vec::new(), "disabled", None);
    }
    let clean_q = clean_market_question_for_search(query);
    let search_q = if clean_q.is_empty() {
        query.to_string()
    } else {
        clean_q
    };
    let tmo = research_timeout();

    // 1) Exa Neural Search
    let exa_key = std::env::var("EXA_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !exa_key.is_empty()
        && let Ok(resp) = state
            .http
            .post("https://api.exa.ai/search")
            .timeout(tmo)
            .header("x-api-key", exa_key)
            .json(&json!({
                "query": search_q,
                "type": "auto",
                "category": "news",
                "numResults": limit,
                "contents": { "highlights": true, "text": { "maxCharacters": 3000 } }
            }))
            .send()
            .await
        && resp.status().is_success()
        && let Ok(data) = resp.json::<Value>().await
        && let Some(arr) = data.get("results").and_then(Value::as_array)
        && !arr.is_empty()
    {
        let hits = arr
            .iter()
            .map(|r| {
                let u = r
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let hl = r
                    .get("highlights")
                    .and_then(Value::as_array)
                    .map(|h| {
                        h.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ... ")
                    })
                    .unwrap_or_default();
                let text = r.get("text").and_then(Value::as_str).unwrap_or("");
                SearchHit {
                    title: r
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("News Update")
                        .to_string(),
                    source: hostname_from_url(&u),
                    url: u,
                    snippet: if !hl.is_empty() {
                        hl.clone()
                    } else {
                        text.chars().take(300).collect()
                    },
                    raw_content: if !text.is_empty() {
                        Some(text.to_string())
                    } else if !hl.is_empty() {
                        Some(hl)
                    } else {
                        None
                    },
                    published_date: r
                        .get("publishedDate")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                }
            })
            .collect();
        return (hits, "exa", None);
    }

    // 2) Tavily Search
    let tavily_key = std::env::var("TAVILY_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !tavily_key.is_empty()
        && let Ok(resp) = state
            .http
            .post("https://api.tavily.com/search")
            .timeout(tmo)
            .json(&json!({
                "api_key": tavily_key,
                "query": search_q,
                "search_depth": "advanced",
                "include_answer": true,
                "include_raw_content": true,
                "max_results": limit
            }))
            .send()
            .await
        && resp.status().is_success()
        && let Ok(data) = resp.json::<Value>().await
        && let Some(arr) = data.get("results").and_then(Value::as_array)
    {
        let ans = data
            .get("answer")
            .and_then(Value::as_str)
            .map(str::to_string);
        let hits = arr
            .iter()
            .map(|r| {
                let u = r
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                SearchHit {
                    title: r
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    source: hostname_from_url(&u),
                    url: u,
                    snippet: r
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    raw_content: r
                        .get("raw_content")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    published_date: None,
                }
            })
            .collect();
        return (hits, "tavily", ans);
    }

    // 3) Serper Search
    let serper_key = std::env::var("SERPER_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !serper_key.is_empty()
        && let Ok(resp) = state
            .http
            .post("https://google.serper.dev/search")
            .timeout(tmo)
            .header("X-API-KEY", serper_key)
            .json(&json!({ "q": search_q, "num": limit }))
            .send()
            .await
        && resp.status().is_success()
        && let Ok(data) = resp.json::<Value>().await
        && let Some(arr) = data.get("organic").and_then(Value::as_array)
    {
        let hits = arr
            .iter()
            .map(|r| {
                let u = r
                    .get("link")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                SearchHit {
                    title: r
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    source: hostname_from_url(&u),
                    url: u,
                    snippet: r
                        .get("snippet")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    raw_content: None,
                    published_date: None,
                }
            })
            .collect();
        return (hits, "serper", None);
    }

    // 4) Keyless Jina Reader + DuckDuckGo Lite fallback
    let target = format!("{DDG_LITE}?q={}", urlencoding_encode(&search_q));
    let jina_url = format!("{JINA_READER}{target}");
    match state
        .http
        .get(&jina_url)
        .timeout(tmo)
        .header("User-Agent", "Mozilla/5.0 (PulsAgent research)")
        .header("X-Respond-With", "markdown")
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(md) = resp.text().await {
                return (parse_ddg_markdown(&md, limit), "ddg", None);
            }
        }
        Ok(resp) => warn!("[research] DDG/Jina HTTP {}", resp.status()),
        Err(e) => warn!("[research] webSearch failed: {e}"),
    }
    (Vec::new(), "none", None)
}

pub async fn read_url(http: reqwest::Client, url: String, max_chars: usize) -> String {
    if !research_enabled() || url.trim().is_empty() {
        return String::new();
    }
    let tmo = research_timeout();
    let fc_key = std::env::var("FIRECRAWL_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !fc_key.is_empty()
        && let Ok(resp) = http
            .post("https://api.firecrawl.dev/v1/scrape")
            .timeout(tmo * 2)
            .bearer_auth(fc_key)
            .json(&json!({ "url": url, "formats": ["markdown"] }))
            .send()
            .await
        && resp.status().is_success()
        && let Ok(data) = resp.json::<Value>().await
        && let Some(md) = data
            .get("data")
            .and_then(|d| d.get("markdown"))
            .and_then(Value::as_str)
    {
        return md.chars().take(max_chars).collect();
    }

    let jina_url = format!("{JINA_READER}{url}");
    if let Ok(resp) = http
        .get(&jina_url)
        .timeout(tmo)
        .header("User-Agent", "Mozilla/5.0 (PulsAgent research)")
        .send()
        .await
        && resp.status().is_success()
        && let Ok(md) = resp.text().await
    {
        return md.chars().take(max_chars).collect();
    }
    String::new()
}

fn extract_relevant(md: &str, query: &str, max_chars: usize) -> String {
    if md.is_empty() {
        return String::new();
    }
    static WORD_RE: OnceLock<Regex> = OnceLock::new();
    let word_re = WORD_RE.get_or_init(|| Regex::new(r"[a-z0-9]{3,}").expect("word"));
    static DATE_RE: OnceLock<Regex> = OnceLock::new();
    let date_re = DATE_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(20\d{2}|\d{1,2}:\d{2}|\d{1,2}\s?(?:am|pm)|jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec|mon|tue|wed|thu|fri|sat|sun)\b").expect("date")
    });
    static IMG_RE: OnceLock<Regex> = OnceLock::new();
    let img_re = IMG_RE.get_or_init(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").expect("img"));
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    let link_re = LINK_RE.get_or_init(|| Regex::new(r"\[([^\]]+)\]\([^)]*\)").expect("link"));

    let q_low = query.to_ascii_lowercase();
    let words: Vec<&str> = word_re.find_iter(&q_low).map(|m| m.as_str()).collect();

    let mut scored: Vec<(usize, usize, String)> = md
        .lines()
        .enumerate()
        .filter_map(|(idx, raw)| {
            let s1 = img_re.replace_all(raw, "");
            let s2 = link_re.replace_all(&s1, "$1");
            let cleaned: String = s2
                .chars()
                .map(|c| if "*_>#|~".contains(c) { ' ' } else { c })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let low = cleaned.to_ascii_lowercase();
            if cleaned.len() <= 3 || low.starts_with("http://") || low.starts_with("https://") {
                return None;
            }
            let mut score = words.iter().filter(|w| low.contains(*w)).count();
            if date_re.is_match(&cleaned) {
                score += 1;
            }
            Some((score, idx, cleaned))
        })
        .collect();

    let mut chosen: Vec<(usize, String)> = if scored.iter().any(|s| s.0 > 0) {
        scored.retain(|s| s.0 > 0);
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.truncate(24);
        scored.into_iter().map(|(_, idx, l)| (idx, l)).collect()
    } else {
        scored.truncate(14);
        scored.into_iter().map(|(_, idx, l)| (idx, l)).collect()
    };
    chosen.sort_by_key(|c| c.0);

    let mut dedup: Vec<String> = Vec::new();
    for (_, line) in chosen {
        if dedup.last().map(String::as_str) != Some(line.as_str()) {
            dedup.push(line);
        }
    }
    dedup.join("\n").chars().take(max_chars).collect()
}

pub async fn research_question(state: &AppState, question: &str, limit: usize) -> ResearchResult {
    let (hits, provider, answer) = web_search(state, question, limit).await;
    if hits.is_empty() {
        return ResearchResult::default();
    }

    let mut brief = String::new();
    if provider == "exa" {
        for (i, h) in hits.iter().enumerate() {
            let body = h
                .raw_content
                .as_deref()
                .map(|rc| {
                    extract_relevant(&rc.chars().take(4000).collect::<String>(), question, 1800)
                })
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| h.snippet.clone());
            let date_tag = h
                .published_date
                .as_deref()
                .map(|d| format!(" · {}", &d[..d.len().min(10)]))
                .unwrap_or_default();
            if !brief.is_empty() {
                brief.push_str("\n\n");
            }
            brief.push_str(&format!(
                "[{}] {} ({}{})\n{}",
                i + 1,
                h.title,
                h.source,
                date_tag,
                body
            ));
        }
    } else if provider == "tavily" {
        if let Some(ans) = answer {
            brief.push_str(&format!("TAVILY AI ANSWER: {ans}\n\n"));
        }
        for (i, h) in hits.iter().enumerate() {
            let body = h
                .raw_content
                .as_deref()
                .map(|rc| {
                    extract_relevant(&rc.chars().take(4000).collect::<String>(), question, 1800)
                })
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| h.snippet.clone());
            if i > 0 {
                brief.push_str("\n\n");
            }
            brief.push_str(&format!("[{}] {} ({})\n{}", i + 1, h.title, h.source, body));
        }
    } else {
        let deep_n = std::env::var("AGENT_RESEARCH_DEEP")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(6)
            .min(hits.len());
        let mut pages = vec![String::new(); deep_n];
        let urls: Vec<String> = hits.iter().take(deep_n).map(|h| h.url.clone()).collect();
        let futs = urls
            .into_iter()
            .map(|u| read_url(state.http.clone(), u, 4000));
        let raw_pages = futures_join_all(futs).await;
        for (i, md) in raw_pages.into_iter().enumerate() {
            pages[i] = extract_relevant(&md, question, 1800);
        }
        for (i, h) in hits.iter().enumerate() {
            let body = if i < deep_n && !pages[i].is_empty() {
                pages[i].clone()
            } else {
                h.snippet.clone()
            };
            if i > 0 {
                brief.push_str("\n\n");
            }
            brief.push_str(&format!("[{}] {} ({})\n{}", i + 1, h.title, h.source, body));
        }
    }

    let sources = hits
        .into_iter()
        .take(10)
        .map(|h| ResearchSource {
            title: h.title,
            url: h.url,
            source: h.source,
        })
        .collect();

    ResearchResult {
        brief: brief.chars().take(5000).collect(),
        sources,
    }
}

async fn futures_join_all<F>(futs: impl IntoIterator<Item = F>) -> Vec<String>
where
    F: std::future::Future<Output = String> + Send + 'static,
{
    let handles: Vec<_> = futs.into_iter().map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(h.await.unwrap_or_default());
    }
    out
}

// ── Upgraded AI Agent Quantitative Calibration & LMSR Pre-Trade Guard ────────

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrierCalibrationReport {
    pub sample_count: usize,
    pub mean_brier_score: f64,
    pub shrinkage_gamma: f64,
    pub raw_probability: f64,
    pub market_prior: f64,
    pub calibrated_probability: f64,
}

fn clamp_prob(p: f64) -> f64 {
    p.clamp(0.01, 0.99)
}

fn logit(p: f64) -> f64 {
    let pc = clamp_prob(p);
    (pc / (1.0 - pc)).ln()
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

/// Calibrate raw LLM forecast probability using historical Brier score log-odds shrinkage
/// toward market consensus so overconfident agents are systematically dampened.
pub fn calibrate_brier_probability(
    outcomes: &[(f64, bool)],
    raw_prob: f64,
    market_prior: f64,
) -> BrierCalibrationReport {
    let n = outcomes.len();
    let mean_brier = if n == 0 {
        0.18 // mild neutral prior (~0.42 avg error)
    } else {
        outcomes
            .iter()
            .map(|(p, y)| {
                let target = if *y { 1.0 } else { 0.0 };
                let diff = clamp_prob(*p) - target;
                diff * diff
            })
            .sum::<f64>()
            / (n as f64)
    };

    // Perfect Brier = 0.0 => gamma = 0.95 (trust agent). Coin-flip Brier = 0.25 => gamma = 0.57.
    // Worse than coin flip Brier >= 0.45 => gamma floors at 0.35 (heavy consensus anchoring).
    let gamma = if n < 3 {
        0.78
    } else {
        (0.95 / (1.0 + 3.0 * mean_brier)).clamp(0.35, 0.95)
    };

    let p_raw = clamp_prob(raw_prob);
    let p_mkt = clamp_prob(market_prior);
    let calibrated = sigmoid(gamma * logit(p_raw) + (1.0 - gamma) * logit(p_mkt));

    BrierCalibrationReport {
        sample_count: n,
        mean_brier_score: (mean_brier * 10_000.0).round() / 10_000.0,
        shrinkage_gamma: (gamma * 1000.0).round() / 1000.0,
        raw_probability: (p_raw * 10_000.0).round() / 10_000.0,
        market_prior: (p_mkt * 10_000.0).round() / 10_000.0,
        calibrated_probability: (calibrated * 10_000.0).round() / 10_000.0,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LmsrImpactReport {
    pub price_before: f64,
    pub price_after: f64,
    pub price_impact: f64,
    pub expected_shares: f64,
    pub avg_entry_price: f64,
    pub recommended_usdc: f64,
    pub throttled: bool,
}

fn lmsr_cost(q_yes: f64, q_no: f64, b: f64) -> f64 {
    let a = q_yes / b;
    let c = q_no / b;
    let m = a.max(c);
    b * (m + ((a - m).exp() + (c - m).exp()).ln())
}

fn lmsr_yes_price(q_yes: f64, q_no: f64, b: f64) -> f64 {
    let diff = ((q_no - q_yes) / b).clamp(-40.0, 40.0);
    1.0 / (1.0 + diff.exp())
}

fn solve_shares_for_cost(q_yes: f64, q_no: f64, b: f64, buy_yes: bool, usdc_spend: f64) -> f64 {
    if usdc_spend <= 0.0 || b <= 0.0 {
        return 0.0;
    }
    let c0 = lmsr_cost(q_yes, q_no, b);
    let mut lo = 0.0_f64;
    let mut hi = (usdc_spend * 100.0).max(usdc_spend + b * 20.0);
    for _ in 0..32 {
        let mid = 0.5 * (lo + hi);
        let c1 = if buy_yes {
            lmsr_cost(q_yes + mid, q_no, b)
        } else {
            lmsr_cost(q_yes, q_no + mid, b)
        };
        if (c1 - c0) < usdc_spend {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

/// Evaluate LMSR pre-trade marginal price shift and throttle stake if slippage/impact exceeds `max_impact`.
pub fn assess_lmsr_price_impact(
    yes_shares: f64,
    no_shares: f64,
    liquidity_b: f64,
    side: &str,
    stake_usdc: f64,
    max_impact: f64,
) -> LmsrImpactReport {
    let b = liquidity_b.max(1.0);
    let buy_yes = !side.eq_ignore_ascii_case("NO");
    let p_yes_before = lmsr_yes_price(yes_shares, no_shares, b);
    let p_before = if buy_yes {
        p_yes_before
    } else {
        1.0 - p_yes_before
    };

    let shares = solve_shares_for_cost(yes_shares, no_shares, b, buy_yes, stake_usdc);
    let p_yes_after = if buy_yes {
        lmsr_yes_price(yes_shares + shares, no_shares, b)
    } else {
        lmsr_yes_price(yes_shares, no_shares + shares, b)
    };
    let p_after = if buy_yes {
        p_yes_after
    } else {
        1.0 - p_yes_after
    };
    let impact = (p_after - p_before).abs();
    let avg_entry = if shares > 1e-9 {
        (stake_usdc / shares).clamp(0.001, 0.999)
    } else {
        p_before
    };

    let (recommended_usdc, throttled) = if impact > max_impact && max_impact > 0.005 {
        // Binary search safe spend whose price impact <= max_impact
        let mut lo = 0.0_f64;
        let mut hi = stake_usdc;
        for _ in 0..20 {
            let mid = 0.5 * (lo + hi);
            let s_mid = solve_shares_for_cost(yes_shares, no_shares, b, buy_yes, mid);
            let py_mid = if buy_yes {
                lmsr_yes_price(yes_shares + s_mid, no_shares, b)
            } else {
                lmsr_yes_price(yes_shares, no_shares + s_mid, b)
            };
            let p_mid = if buy_yes { py_mid } else { 1.0 - py_mid };
            if (p_mid - p_before).abs() <= max_impact {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        ((lo * 100.0).floor() / 100.0, true)
    } else {
        ((stake_usdc * 100.0).round() / 100.0, false)
    };

    LmsrImpactReport {
        price_before: (p_before * 10_000.0).round() / 10_000.0,
        price_after: (p_after * 10_000.0).round() / 10_000.0,
        price_impact: (impact * 10_000.0).round() / 10_000.0,
        expected_shares: (shares * 10_000.0).round() / 10_000.0,
        avg_entry_price: (avg_entry * 10_000.0).round() / 10_000.0,
        recommended_usdc,
        throttled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_market_questions_and_extracts_crypto_tickers() {
        assert_eq!(
            clean_market_question_for_search("Will Bitcoin hit $150k before December 2026?"),
            "Bitcoin hit $150k"
        );
        assert_eq!(
            extract_crypto_symbols("Will $BTC flip $eth before $100k?"),
            vec!["BTC".to_string(), "ETH".to_string()]
        );
    }

    #[test]
    fn brier_calibration_shrinks_miscalibrated_agents_more_than_sharp_ones() {
        let sharp_history = vec![(0.85, true), (0.80, true), (0.15, false), (0.20, false)];
        let weak_history = vec![(0.95, false), (0.90, false), (0.90, false), (0.10, true)];

        let sharp = calibrate_brier_probability(&sharp_history, 0.90, 0.55);
        let weak = calibrate_brier_probability(&weak_history, 0.90, 0.55);

        assert!(sharp.mean_brier_score < 0.05);
        assert!(weak.mean_brier_score > 0.70);
        assert!(sharp.calibrated_probability > weak.calibrated_probability);
        assert!(weak.shrinkage_gamma < sharp.shrinkage_gamma);
    }

    #[test]
    fn lmsr_impact_guard_throttles_oversized_orders_in_thin_pools() {
        let rep = assess_lmsr_price_impact(0.0, 0.0, 10.0, "YES", 15.0, 0.08);
        assert!(rep.price_before > 0.49 && rep.price_before < 0.51);
        assert!(rep.price_impact > 0.08);
        assert!(rep.throttled);
        assert!(rep.recommended_usdc < 15.0 && rep.recommended_usdc > 0.0);

        // Verify recommended size actually keeps impact <= max_impact + tiny rounding eps
        let safe = assess_lmsr_price_impact(0.0, 0.0, 10.0, "YES", rep.recommended_usdc, 0.08);
        assert!(safe.price_impact <= 0.081);
        assert!(!safe.throttled);
    }
}
