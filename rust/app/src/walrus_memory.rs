use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::arc;
use crate::routes_agent::{fetch_recent_walrus_proofs_list, fetch_walrus_blob_bytes};
use crate::state::{AppState, epoch_ms};

const WALRUS_MEMORY_EVALS_KEY: &str = "walrus:memory:evals:recent";
const PENDING_ANCHORS_KEY: &str = "walrus:anchor:pending";


const STOPWORDS: &[&str] = &[
    "will", "the", "and", "for", "with", "that", "this", "from", "before", "after", "into",
    "over", "under", "more", "than", "have", "been", "does", "what", "when", "where", "which",
    "about", "market", "prediction", "price", "win", "match", "game", "spread", "total",
];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveredMemoryBlob {
    pub blob_id: String,
    pub morse_entry_id: String,
    pub market_id: String,
    pub sha256_hash: String,
    pub computed_sha256: String,
    pub sha256_verified: bool,
    pub arc_anchored: Option<bool>,
    pub fetch_source: String,
    pub bytes_length: usize,
    pub agent_id: String,
    pub side: String,
    pub amount_usdc: String,
    pub question: String,
    pub reasoning_excerpt: String,
    pub brier_score: Option<f64>,
    pub schema: String,
    pub relevance_score: f64,
    pub used: bool,
    pub walrus_view_url: String,
    pub timestamp: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEvalTrace {
    pub schema: String,
    pub stored_registry_total: u64,
    pub stored_candidate_pool: usize,
    pub stored_agent_pool: usize,
    pub delivered_count: usize,
    pub verified_count: usize,
    pub rejected_count: usize,
    pub used_count: usize,
    pub utilization_pct: f64,
    pub delivered_blobs: Vec<DeliveredMemoryBlob>,
    pub used_blob_ids: Vec<String>,
    pub memory_impact: String,
}

#[derive(Clone, Debug)]
pub struct DeliveredMemoryContext {
    pub stored_registry_total: u64,
    pub stored_candidate_pool: usize,
    pub stored_agent_pool: usize,
    pub rejected_count: usize,
    pub blobs: Vec<DeliveredMemoryBlob>,
    pub prompt_block: String,
}

#[derive(Clone, Debug)]
struct MemoryCandidate {
    blob_id: String,
    morse_entry_id: String,
    market_id: String,
    sha256_hash: String,
    agent_id: String,
    side: String,
    amount_usdc: String,
    question: String,
    slug: String,
    timestamp: i64,
    relevance_score: f64,
}

const MEMORY_MAINNET_AGGREGATOR: &str = "https://aggregator.walrus-mainnet.walrus.space/v1/blobs";
const MEMORY_TESTNET_AGGREGATOR: &str = "https://aggregator.walrus-testnet.walrus.space/v1/blobs";

fn memory_blob_targets(record: &Value, primary: &str) -> Vec<String> {
    // Only Walrus-specific metadata is authoritative; generic `network` can mean Arc.
    let network = extract_str(record, &["walrusNetwork", "walrus_network", "morseNetwork"]);
    let known = match network.trim().to_ascii_lowercase().as_str() {
        "mainnet" => Some(MEMORY_MAINNET_AGGREGATOR),
        "testnet" => Some(MEMORY_TESTNET_AGGREGATOR),
        _ => None,
    };
    if let Some(base) = known {
        return vec![base.to_string()];
    }
    // Historical records often have only a view URL. Infer *only* from exact
    // canonical origins/paths, never issue a request to a record-supplied URL.
    for key in ["walrusViewUrl", "walrus_view_url", "viewUrl"] {
        if let Some(url) = record.get(key).and_then(Value::as_str) {
            for base in [MEMORY_MAINNET_AGGREGATOR, MEMORY_TESTNET_AGGREGATOR] {
                if url.starts_with(&format!("{base}/")) {
                    return vec![base.to_string()];
                }
            }
        }
    }
    let mut targets = vec![primary.trim_end_matches('/').to_string()];
    for base in [MEMORY_MAINNET_AGGREGATOR, MEMORY_TESTNET_AGGREGATOR] {
        if !targets.iter().any(|s| s == base) {
            targets.push(base.to_string());
        }
    }
    targets
}

async fn fetch_memory_blob(
    http: &crate::reqwest::Client,
    blob_id: &str,
    targets: &[String],
    budget: std::time::Duration,
) -> Result<(Vec<u8>, String), String> {
    // Keep even a stalled primary from consuming the legacy fallback's budget.
    // No shared blob-only cache: it carries no network provenance.
    if blob_id.is_empty() || !blob_id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-') {
        return Err("Invalid Walrus blob ID".to_string());
    }
    let attempt_budget = budget / targets.len().max(1) as u32;
    let mut last_error = "No Walrus aggregator targets".to_string();
    let fetch = async {
        for base in targets {
            let url = format!("{}/{blob_id}", base.trim_end_matches('/'));
            let attempt = async {
                let response = http.get(&url).timeout(attempt_budget).send().await
                    .map_err(|e| e.to_string())?;
                if !response.status().is_success() {
                    return Err(format!("Walrus aggregator returned {}", response.status()));
                }
                let bytes = response.bytes().await.map_err(|e| e.to_string())?.to_vec();
                Ok((bytes, url))
            };
            match tokio::time::timeout(attempt_budget, attempt).await {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(error)) => last_error = error,
                Err(_) => last_error = "Walrus aggregator attempt timed out".to_string(),
            }
        }
        Err(last_error)
    };
    tokio::time::timeout(budget, fetch).await
        .map_err(|_| "Walrus memory fetch budget exceeded".to_string())?
}

fn normalize_hex_hash(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("0x") {
        trimmed
    } else {
        format!("0x{trimmed}")
    }
}

pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("0x{}", hex::encode(hasher.finalize()))
}

pub fn tokenize_terms(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|tok| tok.len() >= 3 && !STOPWORDS.contains(&tok.as_str()))
        .collect()
}

/// Score relevance of a stored Walrus memory candidate to the target `(agent_key, slug, question)`.
pub fn score_memory_relevance(
    target_agent: &str,
    target_terms: &HashSet<String>,
    candidate_agent: &str,
    candidate_text: &str,
    recency_rank: usize,
) -> f64 {
    let cand_terms = tokenize_terms(candidate_text);
    let overlap = target_terms.intersection(&cand_terms).count() as f64;
    let union = target_terms.union(&cand_terms).count().max(1) as f64;
    let jaccard = overlap / union;

    let same_agent = !target_agent.is_empty()
        && candidate_agent
            .to_ascii_lowercase()
            .contains(&target_agent.to_ascii_lowercase());
    let agent_bonus = if same_agent { 2.2 } else { 0.4 };
    let overlap_bonus = overlap * 1.6 + jaccard * 4.0;
    let recency_bonus = 1.0 / (1.0 + (recency_rank as f64) * 0.08);

    ((agent_bonus + overlap_bonus + recency_bonus) * 100.0).round() / 100.0
}

fn parse_u64_loose(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<u64>().ok()
}

fn extract_str(v: &Value, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(s) = v.get(k).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Some(n) = v.get(k).and_then(Value::as_i64) {
            return n.to_string();
        }
        if let Some(n) = v.get(k).and_then(Value::as_u64) {
            return n.to_string();
        }
    }
    String::new()
}

fn is_sealed_ciphertext_candidate(v: &Value) -> bool {
    let slug = extract_str(v, &["slug"]).to_ascii_lowercase();
    if slug.starts_with("signal-vault-") || slug.contains("sealed-signal") {
        return true;
    }
    if v.get("proofType").and_then(Value::as_u64) == Some(3) {
        return true;
    }
    false
}

/// Step 1 (STORED) + Step 2 (DELIVERED):
/// Retrieve top relevant prior Walrus blobs for `(agent_key, slug, question)`,
/// fetch raw bytes from Walrus Aggregator (via shared L1/Valkey/Aggregator loader),
/// verify local SHA-256 against the committed hash and live Arc `PulsWalrusRegistry.isAnchored()`,
/// and build a clean verified memory block for the LLM context window.
pub async fn deliver_verified_walrus_memory(
    state: &AppState,
    agent_key: &str,
    slug: &str,
    question: &str,
    max_blobs: usize,
) -> DeliveredMemoryContext {
    let mut raw_proofs = Vec::<Value>::new();
    let mut seen_blobs = HashSet::<String>::new();

    if let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_scalar::<_, String>(
            "SELECT body FROM notifications WHERE type = 'walrus_proof' AND body IS NOT NULL ORDER BY created_at DESC LIMIT 160",
        )
        .fetch_all(pool)
        .await
    {
        for raw in rows {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                let bid = extract_str(&val, &["walrusBlobId", "walrus_blob_id"]);
                if !bid.is_empty() && seen_blobs.insert(bid) {
                    raw_proofs.push(val);
                }
            }
        }
    }

    for val in fetch_recent_walrus_proofs_list(state).await {
        let bid = extract_str(&val, &["walrusBlobId", "walrus_blob_id"]);
        if !bid.is_empty() && seen_blobs.insert(bid) {
            raw_proofs.push(val);
        }
    }

    let registry_total = arc::get_walrus_registry_total(state)
        .await
        .unwrap_or(raw_proofs.len() as u64);

    let target_terms = tokenize_terms(&format!("{question} {slug}"));
    let clean_agent = agent_key.trim().to_ascii_lowercase();

    let mut candidates = Vec::<MemoryCandidate>::new();
    let mut stored_agent_pool = 0usize;

    for (idx, item) in raw_proofs.iter().enumerate() {
        if is_sealed_ciphertext_candidate(item) {
            continue;
        }
        let blob_id = extract_str(item, &["walrusBlobId", "walrus_blob_id"]);
        let sha256_hash = normalize_hex_hash(&extract_str(item, &["sha256Hash", "sha256_hash"]));
        if blob_id.len() < 8 || sha256_hash.len() < 64 {
            continue;
        }
        let item_agent = extract_str(item, &["agentId", "agentKey", "agent_id"]);
        if !clean_agent.is_empty() && item_agent.to_ascii_lowercase().contains(&clean_agent) {
            stored_agent_pool += 1;
        }
        let item_q = extract_str(item, &["question"]);
        let item_slug = extract_str(item, &["slug"]);
        // Skip memory-eval meta receipts from feeding back recursively unless nothing else exists
        if item_slug.starts_with("memory-eval-") {
            continue;
        }
        let rel = score_memory_relevance(
            &clean_agent,
            &target_terms,
            &item_agent,
            &format!("{item_q} {item_slug}"),
            idx,
        );
        candidates.push(MemoryCandidate {
            blob_id,
            morse_entry_id: extract_str(item, &["morseEntryId", "entryId"]),
            market_id: extract_str(item, &["marketId", "market_id"]),
            sha256_hash,
            agent_id: if item_agent.is_empty() {
                "swarm".to_string()
            } else {
                item_agent
            },
            side: extract_str(item, &["side"]),
            amount_usdc: extract_str(item, &["amountUsdc", "amount_usdc"]),
            question: item_q,
            slug: item_slug,
            timestamp: item
                .get("timestamp")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            relevance_score: rel,
        });
    }

    let stored_candidate_pool = candidates.len();
    candidates.sort_by(|a, b| {
        b.relevance_score
            .partial_cmp(&a.relevance_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.timestamp.cmp(&a.timestamp))
    });

    let inspect_limit = (max_blobs + 2).min(candidates.len());
    let mut delivered = Vec::<DeliveredMemoryBlob>::new();
    let mut rejected_count = 0usize;

    // Fetch & verify candidate blobs concurrently in a small bounded batch
    let batch = candidates.into_iter().take(inspect_limit).collect::<Vec<_>>();
    let mut futs = Vec::with_capacity(batch.len());
    for cand in batch {
        futs.push(async move {
            let fetched = fetch_walrus_blob_bytes(state, &cand.blob_id).await;
            let (bytes, _ct, source) = match fetched {
                Ok(v) => v,
                Err(e) => {
                    warn!(
                        "[walrus_memory] blob {} fetch skipped ({}): {}",
                        cand.blob_id, e.0, e.1
                    );
                    return (cand, None);
                }
            };
            let computed = compute_sha256_hex(&bytes);
            let sha_ok = computed == cand.sha256_hash;

            let arc_anchored = if let Some(mid) = parse_u64_loose(&cand.market_id) {
                let anchor_ck = format!("walrus:arc:anchored:{mid}:{computed}");
                if state
                    .valkey
                    .get_json(&anchor_ck)
                    .await
                    .and_then(|v| v.as_bool())
                    == Some(true)
                {
                    Some(true)
                } else {
                    match arc::is_walrus_proof_anchored(state, mid, &computed).await {
                        Ok(true) => {
                            state.valkey.set_json(&anchor_ck, &json!(true), 604_800).await;
                            Some(true)
                        }
                        Ok(false) => Some(false),
                        Err(_) => None,
                    }
                }
            } else {
                None
            };

            (cand, Some((bytes, source.to_string(), computed, sha_ok, arc_anchored)))
        });
    }

    let results = futures_or_join_all(futs).await;

    for (cand, outcome) in results {
        if delivered.len() >= max_blobs {
            break;
        }
        let Some((bytes, fetch_source, computed_sha256, sha256_verified, arc_anchored)) = outcome
        else {
            continue;
        };

        // Integrity gate: NEVER deliver unverified or tampered blobs into LLM context.
        if !sha256_verified || arc_anchored == Some(false) {
            rejected_count += 1;
            continue;
        }

        let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let schema = extract_str(&parsed, &["schema"]);
        // Skip encrypted ciphertexts that have no readable thesis
        if schema == "puls.walrus-alpha-vault.v1" || parsed.get("ciphertextB64").is_some() {
            continue;
        }

        let reasoning_raw = extract_str(&parsed, &["reasoning", "thesis", "teaser"]);
        let reasoning_excerpt: String = reasoning_raw.chars().take(240).collect();
        if reasoning_excerpt.is_empty() {
            continue;
        }

        let brier_score = parsed
            .get("brier")
            .and_then(|b| b.get("meanBrierScore").or_else(|| b.get("mean_brier_score")))
            .and_then(Value::as_f64);

        let side = if !cand.side.is_empty() {
            cand.side.clone()
        } else {
            extract_str(&parsed, &["side"])
        };
        let amount_usdc = if !cand.amount_usdc.is_empty() {
            cand.amount_usdc.clone()
        } else {
            parsed
                .get("amountUsdc")
                .and_then(Value::as_f64)
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| extract_str(&parsed, &["amountUsdc", "priceUsdc"]))
        };
        let agent_id = if !cand.agent_id.is_empty() && cand.agent_id != "swarm" {
            cand.agent_id.clone()
        } else {
            let from_blob = extract_str(&parsed, &["agentKey", "agentId"]);
            if from_blob.is_empty() {
                "swarm".to_string()
            } else {
                from_blob
            }
        };
        let q_text = if !cand.question.is_empty() {
            cand.question.clone()
        } else {
            let from_blob = extract_str(&parsed, &["question", "slug"]);
            if from_blob.is_empty() {
                cand.slug.clone()
            } else {
                from_blob
            }
        };

        delivered.push(DeliveredMemoryBlob {
            walrus_view_url: format!("{}/{}", crate::morse::aggregator_base(), cand.blob_id),
            blob_id: cand.blob_id,
            morse_entry_id: cand.morse_entry_id,
            market_id: if cand.market_id.is_empty() {
                "1".to_string()
            } else {
                cand.market_id
            },
            sha256_hash: cand.sha256_hash,
            computed_sha256,
            sha256_verified,
            arc_anchored,
            fetch_source,
            bytes_length: bytes.len(),
            agent_id,
            side,
            amount_usdc,
            question: q_text,
            reasoning_excerpt,
            brier_score,
            schema: if schema.is_empty() {
                "puls.swarm-decision.v2".to_string()
            } else {
                schema
            },
            relevance_score: cand.relevance_score,
            used: false,
            timestamp: cand.timestamp,
        });
    }

    let prompt_block = format_memory_prompt_block(&delivered);

    DeliveredMemoryContext {
        stored_registry_total: registry_total,
        stored_candidate_pool,
        stored_agent_pool,
        rejected_count,
        blobs: delivered,
        prompt_block,
    }
}

async fn futures_or_join_all<F, T>(futs: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    // Simple concurrent execution without requiring an extra `futures` crate import
    // when small bounded batches (<= 8) run via JoinSet-free sequential or tokio::join.
    // Since `futs` borrow `&AppState`, run via a lightweight `tokio::task` or poll all concurrently.
    // We use a tiny FuturesUnordered-free poll_fn to run all futures concurrently on the current task!
    let mut pinned: Vec<std::pin::Pin<Box<F>>> = futs.into_iter().map(Box::pin).collect();
    let len = pinned.len();
    let mut outputs: Vec<Option<T>> = (0..len).map(|_| None).collect();
    let mut remaining = len;

    std::future::poll_fn(|cx| {
        for i in 0..len {
            if outputs[i].is_some() {
                continue;
            }
            if let std::task::Poll::Ready(val) = pinned[i].as_mut().poll(cx) {
                outputs[i] = Some(val);
                remaining -= 1;
            }
        }
        if remaining == 0 {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;

    outputs.into_iter().flatten().collect()
}

pub fn format_memory_prompt_block(blobs: &[DeliveredMemoryBlob]) -> String {
    if blobs.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\nVerified Walrus Agent Memory (fetched from Walrus Aggregator, SHA-256 verified against Arc PulsWalrusRegistry):\n",
    );
    for b in blobs {
        let anchor_tag = match b.arc_anchored {
            Some(true) => "Arc anchored",
            Some(false) => "unanchored",
            None => "SHA-256 verified",
        };
        let brier_tag = b
            .brier_score
            .map(|v| format!(", brier={v:.3}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "- [blob:{}] (Morse #{}, {}, agent={}, side={}, stake=${}{} ): Market=\"{}\" | Prior reasoning: \"{}\"\n",
            b.blob_id,
            if b.morse_entry_id.is_empty() {
                "n/a"
            } else {
                &b.morse_entry_id
            },
            anchor_tag,
            b.agent_id,
            b.side,
            if b.amount_usdc.is_empty() {
                "0.00"
            } else {
                &b.amount_usdc
            },
            brier_tag,
            b.question,
            b.reasoning_excerpt,
        ));
    }
    out.push_str(
        "Instruction: Use any relevant verified Walrus memory above to calibrate your probability, avoid repeating crowd-chasing biases, or reinforce proven edges. Return the exact blob IDs you relied on in `citedMemoryBlobs` and briefly explain how they shaped your decision in `memoryImpact`.\n",
    );
    out
}

/// Step 3 (USED):
/// Cross-check the LLM's `citedMemoryBlobs` + inline citations in `reasoning` / `memoryImpact`
/// strictly against the actually delivered & verified Walrus blobs (0% hallucinated citations).
pub fn finalize_memory_eval_trace(
    mut ctx: DeliveredMemoryContext,
    parsed_llm: &Value,
    reasoning: &str,
) -> MemoryEvalTrace {
    let mut raw_cited = Vec::<String>::new();
    if let Some(arr) = parsed_llm.get("citedMemoryBlobs").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                let cleaned = s.trim().trim_start_matches("blob:").trim();
                if !cleaned.is_empty() {
                    raw_cited.push(cleaned.to_string());
                }
            }
        }
    }

    let memory_impact = parsed_llm
        .get("memoryImpact")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if ctx.blobs.is_empty() {
                "No prior verified Walrus memory blobs were available for this evaluation."
                    .to_string()
            } else {
                "Evaluated verified Walrus decision history before sizing conviction.".to_string()
            }
        });

    let combined_text = format!("{reasoning} {memory_impact}");
    let mut used_blob_ids = Vec::<String>::new();

    for blob in &mut ctx.blobs {
        let prefix10: String = blob.blob_id.chars().take(10).collect();
        let explicitly_cited = raw_cited.iter().any(|c| {
            c == &blob.blob_id
                || (c.len() >= 8 && blob.blob_id.starts_with(c.as_str()))
                || (prefix10.len() >= 8 && c.starts_with(&prefix10))
        });
        let inline_cited = combined_text.contains(&blob.blob_id)
            || (prefix10.len() >= 10 && combined_text.contains(&prefix10));

        if explicitly_cited || inline_cited {
            blob.used = true;
            used_blob_ids.push(blob.blob_id.clone());
        }
    }

    let delivered_count = ctx.blobs.len();
    let verified_count = ctx.blobs.iter().filter(|b| b.sha256_verified).count();
    let used_count = used_blob_ids.len();
    let utilization_pct = if delivered_count > 0 {
        (((used_count as f64) / (delivered_count as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    MemoryEvalTrace {
        schema: "puls.walrus-memory-eval.v1".to_string(),
        stored_registry_total: ctx.stored_registry_total,
        stored_candidate_pool: ctx.stored_candidate_pool,
        stored_agent_pool: ctx.stored_agent_pool,
        delivered_count,
        verified_count,
        rejected_count: ctx.rejected_count,
        used_count,
        utilization_pct,
        delivered_blobs: ctx.blobs,
        used_blob_ids,
        memory_impact,
    }
}

/// Persist a summary of a live `Stored -> Delivered -> Used` evaluation run into Valkey + Postgres.
pub async fn record_memory_eval_run(state: &AppState, summary: Value) {
    let mut items = state
        .valkey
        .get_json(WALRUS_MEMORY_EVALS_KEY)
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    items.insert(0, summary.clone());
    items.truncate(40);
    state
        .valkey
        .set_json(WALRUS_MEMORY_EVALS_KEY, &Value::Array(items), 604_800)
        .await;
    state.valkey.mark_stale("v1:walrus:memory-eval:stats");

    if let Some(pool) = state.pg.as_ref()
        && let Ok(body_str) = serde_json::to_string(&summary)
    {
        let title = summary
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("memory-eval");
        let _ = sqlx::query(
            "INSERT INTO notifications (user_id, title, body, type, read) VALUES ('walrus_memory_eval', $1, $2, 'walrus_memory_eval', true)",
        )
        .bind(title)
        .bind(&body_str)
        .execute(pool)
        .await;
    }
}

/// Queue an eval receipt whose Walrus anchor could not be written inside the request
/// budget. The queue lives in Valkey, so a backend restart does not lose it.
pub async fn queue_pending_anchor(
    state: &AppState,
    market_id: u64,
    slug: &str,
    payload: Value,
    eval_id: &str,
    agent_key: &str,
    question: &str,
    side: &str,
    amount: &str,
    anchor_onchain: bool,
) {
    let mut items = state
        .valkey
        .get_json(PENDING_ANCHORS_KEY)
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    // one entry per eval, newest attempt metadata kept
    items.retain(|it| it.get("evalId").and_then(Value::as_str) != Some(eval_id));
    items.insert(
        0,
        json!({
            "evalId": eval_id,
            "marketId": market_id,
            "slug": slug,
            "payload": payload,
            "agentKey": agent_key,
            "question": question,
            "side": side,
            "amount": amount,
            "anchorOnchain": anchor_onchain,
            "attempts": 0,
            "queuedAt": crate::state::epoch_ms() / 1000,
        }),
    );
    items.truncate(60);
    state
        .valkey
        .set_json(PENDING_ANCHORS_KEY, &Value::Array(items), 604_800)
        .await;
    tracing::info!("[memory-eval] {eval_id} queued for a later Walrus anchor");
}

/// Drain the pending-anchor queue. Runs on boot and every minute, so a receipt
/// queued before a restart still lands once Walrus accepts writes again.
pub async fn drain_pending_anchors(state: &Arc<AppState>) {
    const MAX_ATTEMPTS: u64 = 240;

    let items = state
        .valkey
        .get_json(PENDING_ANCHORS_KEY)
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    if items.is_empty() {
        return;
    }

    let mut kept: Vec<Value> = Vec::new();
    for mut item in items {
        let attempts = item.get("attempts").and_then(Value::as_u64).unwrap_or(0) + 1;
        let eval_id = item
            .get("evalId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let slug = item
            .get("slug")
            .and_then(Value::as_str)
            .unwrap_or("memory-eval")
            .to_string();
        let market_id = item.get("marketId").and_then(Value::as_u64).unwrap_or(1);
        let payload = item.get("payload").cloned().unwrap_or(Value::Null);
        let anchor_onchain = item
            .get("anchorOnchain")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let agent_key = item
            .get("agentKey")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let question = item
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let side = item
            .get("side")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let amount = item
            .get("amount")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let res = state
            .morse
            .record_proof_with_budget(
                crate::morse::RecordProofInput {
                    market_id,
                    slug,
                    proof_type: crate::morse::PROOF_TYPE_AI_TRADE_RECEIPT,
                    payload,
                    anchor_onchain,
                },
                std::time::Duration::from_secs(60),
            )
            .await;

        match res {
            Ok(pr) => {
                let sui_tx_url = pr
                    .sui_tx_digest
                    .as_deref()
                    .map(|d| format!("https://suiscan.xyz/testnet/tx/{d}"));
                let arc_anchor_url = pr
                    .anchor
                    .as_ref()
                    .map(|a| format!("https://testnet.arcscan.app/tx/{}", a.tx_hash));
                let explorers = json!({
                    "arcAnchorTx": arc_anchor_url,
                    "suiTx": sui_tx_url,
                    "walrusBlob": pr.walrus_view_url,
                });
                mark_eval_anchored(state, &eval_id, json!(pr), explorers).await;
                tracing::info!("[memory-eval] queued anchor landed for {eval_id} after {attempts} tries");
            }
            Err(e) => {
                if attempts >= MAX_ATTEMPTS {
                    tracing::warn!("[memory-eval] dropping {eval_id} after {attempts} tries: {e}");
                    continue;
                }
                item["attempts"] = json!(attempts);
                item["lastError"] = json!(e);
                kept.push(item);
            }
        }
    }

    if kept.len() > 60 {
        kept.truncate(60);
    }
    state
        .valkey
        .set_json(PENDING_ANCHORS_KEY, &Value::Array(kept), 604_800)
        .await;
}

/// Boot-time worker: retries queued anchors until Walrus accepts writes.
pub fn spawn_anchor_keeper(state: Arc<AppState>) {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(90));
        loop {
            tick.tick().await;
            drain_pending_anchors(&state).await;
        }
    });
}

/// Patch a stored eval run once its deferred Walrus anchor finally lands.
pub async fn mark_eval_anchored(state: &AppState, eval_id: &str, proof: Value, explorers: Value) {
    let mut items = state
        .valkey
        .get_json(WALRUS_MEMORY_EVALS_KEY)
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut changed = false;
    for item in items.iter_mut() {
        if item.get("evalId").and_then(Value::as_str) == Some(eval_id) {
            item["evalProof"] = proof.clone();
            item["explorers"] = explorers.clone();
            item["anchoring"] = json!({"status": "anchored", "late": true});
            changed = true;
            break;
        }
    }
    if changed {
        state
            .valkey
            .set_json(WALRUS_MEMORY_EVALS_KEY, &Value::Array(items), 604_800)
            .await;
        state.valkey.mark_stale("v1:walrus:memory-eval:stats");
    }
}

pub async fn fetch_recent_memory_evals(state: &AppState) -> Vec<Value> {
    let mut items = state
        .valkey
        .get_json(WALRUS_MEMORY_EVALS_KEY)
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();

    if items.is_empty()
        && let Some(pool) = state.pg.as_ref()
        && let Ok(rows) = sqlx::query_scalar::<_, String>(
            "SELECT body FROM notifications WHERE type = 'walrus_memory_eval' AND body IS NOT NULL ORDER BY created_at DESC LIMIT 40",
        )
        .fetch_all(pool)
        .await
    {
        for raw in rows {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                items.push(v);
            }
        }
        if !items.is_empty() {
            state
                .valkey
                .set_json(
                    WALRUS_MEMORY_EVALS_KEY,
                    &Value::Array(items.clone()),
                    604_800,
                )
                .await;
        }
    }

    items
}

pub async fn compute_memory_eval_stats(state: &AppState) -> Value {
    let (recent, total_proofs) = tokio::join!(
        fetch_recent_memory_evals(state),
        arc::get_walrus_registry_total(state),
    );
    let stored_total = total_proofs.unwrap_or(0);
    let runs_tracked = recent.len();

    let mut total_delivered = 0usize;
    let mut total_verified = 0usize;
    let mut total_used = 0usize;
    let mut total_rejected = 0usize;
    let mut ab_runs = 0usize;
    let mut ab_delta_runs = 0usize;

    for r in &recent {
        let eval = r.get("memoryEval").unwrap_or(r);
        total_delivered += eval
            .get("deliveredCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        total_verified += eval
            .get("verifiedCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        total_used += eval
            .get("usedCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        total_rejected += eval
            .get("rejectedCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;

        if let Some(delta) = r.get("delta") {
            ab_runs += 1;
            let conf_changed = delta
                .get("confidenceDeltaPct")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                != 0;
            let side_changed = delta
                .get("sideChanged")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let kelly_changed = delta
                .get("kellyDeltaUsdc")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .abs()
                >= 0.01;
            if conf_changed || side_changed || kelly_changed {
                ab_delta_runs += 1;
            }
        }
    }

    let utilization_pct = if total_delivered > 0 {
        (((total_used as f64) / (total_delivered as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let verification_rate_pct = if total_delivered + total_rejected > 0 {
        (((total_verified as f64) / ((total_delivered + total_rejected) as f64)) * 1000.0).round()
            / 10.0
    } else {
        100.0
    };

    let latest_ab = recent.iter().find(|r| r.get("noMemoryRun").is_some()).cloned();

    json!({
        "ok": true,
        "framework": "Stored -> Delivered -> Used + No-Memory Run",
        "storedRegistryTotal": stored_total,
        "runsTracked": runs_tracked,
        "totalDeliveredBlobs": total_delivered,
        "totalVerifiedBlobs": total_verified,
        "totalRejectedBlobs": total_rejected,
        "totalUsedBlobs": total_used,
        "utilizationPct": utilization_pct,
        "verificationRatePct": verification_rate_pct,
        "abRunsTracked": ab_runs,
        "abDecisionShiftCount": ab_delta_runs,
        "latestAbEval": latest_ab,
        "recentEvals": recent.into_iter().take(12).collect::<Vec<_>>(),
        "updatedAtMs": epoch_ms(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_blob(id: &str, q: &str) -> DeliveredMemoryBlob {
        DeliveredMemoryBlob {
            blob_id: id.to_string(),
            morse_entry_id: "1993".to_string(),
            market_id: "1".to_string(),
            sha256_hash: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_string(),
            computed_sha256: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_string(),
            sha256_verified: true,
            arc_anchored: Some(true),
            fetch_source: "walrus_aggregator".to_string(),
            bytes_length: 412,
            agent_id: "vega".to_string(),
            side: "NO".to_string(),
            amount_usdc: "0.35".to_string(),
            question: q.to_string(),
            reasoning_excerpt: "Spread looked stretched vs recent form.".to_string(),
            brier_score: Some(0.142),
            schema: "puls.swarm-decision.v2".to_string(),
            relevance_score: 5.5,
            used: false,
            walrus_view_url: format!("{}/{id}", crate::morse::aggregator_base()),
            timestamp: 1_796_900_000,
        }
    }

    #[test]
    fn legacy_memory_targets_include_both_networks_without_trusting_record_urls() {
        let primary = "https://aggregator.walrus-mainnet.walrus.space/v1/blobs";
        let targets = memory_blob_targets(&json!({"walrusViewUrl": "http://127.0.0.1/private"}), primary);
        assert_eq!(targets, vec![primary.to_string(),
            "https://aggregator.walrus-testnet.walrus.space/v1/blobs".to_string()]);
        let explicit = memory_blob_targets(&json!({"walrusNetwork": "testnet"}), primary);
        assert_eq!(explicit, vec!["https://aggregator.walrus-testnet.walrus.space/v1/blobs".to_string()]);
    }

    #[tokio::test]
    async fn legacy_memory_fetch_recovers_after_primary_404_with_exact_source_url() {
        use axum::{Router, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/mainnet/{id}", get(|| async { axum::http::StatusCode::NOT_FOUND }))
            .route("/testnet/{id}", get(|| async { "historical bytes" }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let targets = vec![format!("{base}/mainnet"), format!("{base}/testnet")];
        let result = fetch_memory_blob(&crate::reqwest::Client::new(), "old_blob_id", &targets,
            std::time::Duration::from_secs(1)).await.unwrap();
        assert_eq!(result.0, b"historical bytes");
        assert_eq!(result.1, format!("{base}/testnet/old_blob_id"));
        server.abort();
    }

    #[test]
    fn relevance_scores_overlapping_same_agent_highest() {
        let target = tokenize_terms("Spread: Venezia FC (-4.5) Serie A");
        let high = score_memory_relevance(
            "vega",
            &target,
            "vega",
            "Spread: Venezia FC (-5.5) Serie A",
            2,
        );
        let peer_overlap = score_memory_relevance(
            "vega",
            &target,
            "atlas",
            "Spread: Venezia FC (-5.5) Serie A",
            2,
        );
        let unrelated = score_memory_relevance(
            "vega",
            &target,
            "nova",
            "Will Ledger IPO before 2028?",
            0,
        );
        assert!(high > peer_overlap);
        assert!(peer_overlap > unrelated);
    }

    #[test]
    fn sha256_detects_single_byte_tamper() {
        let original = br#"{"schema":"puls.swarm-decision.v3","side":"NO","amountUsdc":0.35}"#;
        let mut tampered = original.to_vec();
        tampered[42] ^= 0x01;
        let h1 = compute_sha256_hex(original);
        let h2 = compute_sha256_hex(&tampered);
        assert_eq!(h1.len(), 66);
        assert!(h1.starts_with("0x"));
        assert_ne!(h1, h2);
    }

    #[test]
    fn finalize_trace_rejects_hallucinated_citations_and_tracks_utilization() {
        let b1 = sample_blob("YZUDAILxpssch6t9jI0bvgd0nyooYkzdWLl-DoXHgeI", "Venezia -4.5");
        let b2 = sample_blob("TZUMqNIxc7Cp6pEGdvRrSYj07eZDg4g8E4ewMFLSays", "Venezia -5.5");
        let b3 = sample_blob("AuD1wcG4ye0rTwW8kXn7gUxJIH18kIS2Er698ea7aaQ", "Cagliari O/U 7.5");

        let prompt_block = format_memory_prompt_block(&[b1.clone(), b2.clone(), b3.clone()]);
        assert!(prompt_block.contains("[blob:YZUDAILxpssch6t9jI0bvgd0nyooYkzdWLl-DoXHgeI]"));
        assert!(prompt_block.contains("Arc anchored"));

        let ctx = DeliveredMemoryContext {
            stored_registry_total: 1798,
            stored_candidate_pool: 40,
            stored_agent_pool: 12,
            rejected_count: 0,
            blobs: vec![b1, b2, b3],
            prompt_block,
        };

        let llm_out = json!({
            "citedMemoryBlobs": [
                "YZUDAILxpssch6t9jI0bvgd0nyooYkzdWLl-DoXHgeI",
                "FAKE_HALLUCINATED_BLOB_ID_999999999999"
            ],
            "memoryImpact": "Adjusted conviction using verified blob TZUMqNIxc7Cp6pEGdvRr."
        });

        let trace = finalize_memory_eval_trace(
            ctx,
            &llm_out,
            "Prior Venezia evidence confirms fading the wide handicap.",
        );

        assert_eq!(trace.delivered_count, 3);
        assert_eq!(trace.verified_count, 3);
        assert_eq!(trace.used_count, 2); // b1 explicit + b2 inline prefix; FAKE rejected!
        assert_eq!(trace.utilization_pct, 66.7);
        assert_eq!(trace.used_blob_ids.len(), 2);
        assert!(trace.delivered_blobs[0].used);
        assert!(trace.delivered_blobs[1].used);
        assert!(!trace.delivered_blobs[2].used);
    }
}
