use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::warn;
use uuid::Uuid;

use crate::arc::{self, AnchorReceipt};

pub const PROOF_TYPE_AI_TRADE_RECEIPT: u8 = 1;
pub const PROOF_TYPE_MARKET_RESOLUTION: u8 = 2;

pub const COLLECTION_TRADE_PROOFS: &str = "trade-proofs";
pub const COLLECTION_RESOLUTIONS: &str = "resolutions";

fn ansi_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])").expect("valid ansi regex")
    })
}

fn safe_slug_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}$").expect("valid slug regex"))
}

pub fn strip_ansi(input: &str) -> String {
    ansi_regex().replace_all(input, "").into_owned()
}

pub fn validate_slug(value: &str, label: &str) -> Result<(), String> {
    if !safe_slug_regex().is_match(value) {
        return Err(format!(
            "Invalid {label}: must match ^[a-zA-Z0-9][a-zA-Z0-9._-]{{0,127}}$"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MorseOutput {
    pub entry_id: String,
    pub sui_tx_digest: Option<String>,
    pub walrus_blob_id: String,
    pub walrus_view_url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MorseJsonOutput {
    #[serde(alias = "entry_id", alias = "id")]
    entry_id: Option<serde_json::Value>,
    #[serde(alias = "sui_tx_digest", alias = "txDigest", alias = "digest")]
    sui_tx_digest: Option<String>,
    #[serde(alias = "walrus_blob_id", alias = "blobId", alias = "blob_id")]
    walrus_blob_id: Option<String>,
    #[serde(alias = "walrus_view_url", alias = "viewUrl")]
    walrus_view_url: Option<String>,
}

fn json_value_to_id(v: Option<serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn parse_morse_stdout(raw_stdout: &str) -> Result<MorseOutput, String> {
    let clean = strip_ansi(raw_stdout).trim().to_string();
    if clean.is_empty() {
        return Err("Morse CLI returned empty stdout".to_string());
    }

    let json_candidate = if clean.starts_with('{') {
        Some(clean.as_str())
    } else {
        clean
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| l.starts_with('{') && l.ends_with('}'))
    };

    if let Some(raw_json) = json_candidate
        && let Ok(parsed) = serde_json::from_str::<MorseJsonOutput>(raw_json)
        && let (Some(entry_id), Some(walrus_blob_id)) = (
            json_value_to_id(parsed.entry_id),
            parsed.walrus_blob_id.filter(|s| !s.trim().is_empty()),
        )
    {
        let walrus_view_url = parsed
            .walrus_view_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                format!("https://aggregator.walrus-testnet.walrus.space/v1/blobs/{walrus_blob_id}")
            });
        return Ok(MorseOutput {
            entry_id,
            sui_tx_digest: parsed.sui_tx_digest.filter(|s| !s.trim().is_empty()),
            walrus_blob_id,
            walrus_view_url,
        });
    }

    let extract = |patterns: &[&str]| -> Option<String> {
        for pat in patterns {
            if let Ok(re) = Regex::new(pat)
                && let Some(caps) = re.captures(&clean)
                && let Some(m) = caps.get(1)
            {
                let val = m.as_str().trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
        None
    };

    let entry_id = extract(&[
        r"(?i)(?:entryId|entry_id|Entry\s*ID)\s*[:=]\s*([^\s,\n]+)",
        r"(?i)\bentry\s+#(\d+)\b",
        r"(?i)\bentry\s+([a-zA-Z0-9_-]{6,})",
    ]);
    let sui_tx_digest = extract(&[
        r"(?i)(?:suiTxDigest|sui_tx_digest|Sui\s*Tx(?:\s*Digest)?|txDigest|Digest)\s*[:=]\s*([^\s,\n]+)",
        r"(?i)\(\s*tx\s*:\s*([^)\s]+)\s*\)",
    ]);
    let mut walrus_view_url = extract(&[
        r"(?i)(?:walrusViewUrl|walrus_view_url|View\s*URL|Walrus\s*URL|view)\s*[:=]\s*(https?://[^\s,\n]+)",
        r"(https?://[^\s]*walrus[^\s]*/v1/blobs/[^\s,\n]+)",
        r"(https?://[^\s]*walrus[^\s]*/blobs/[^\s,\n]+)",
    ]);
    let walrus_blob_id = extract(&[
        r"(?i)(?:walrusBlobId|walrus_blob_id|Walrus\s*Blob\s*ID|blobId|Blob\s*ID)\s*[:=]\s*([^\s,\n]+)",
    ])
    .or_else(|| {
        walrus_view_url
            .as_deref()
            .and_then(|u| u.rsplit("/blobs/").next())
            .map(|s| s.split(['?', '#', '/']).next().unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty())
    });

    match (entry_id, walrus_blob_id) {
        (Some(eid), Some(bid)) => {
            if walrus_view_url.is_none() {
                walrus_view_url = Some(format!(
                    "https://aggregator.walrus-testnet.walrus.space/v1/blobs/{bid}"
                ));
            }
            Ok(MorseOutput {
                entry_id: eid,
                sui_tx_digest,
                walrus_blob_id: bid,
                walrus_view_url: walrus_view_url.unwrap_or_default(),
            })
        }
        _ => Err(format!("Failed to parse Morse CLI output: {clean}")),
    }
}

#[async_trait]
pub trait MorseRunner: Send + Sync {
    async fn run_entry_add(
        &self,
        args: Vec<String>,
        timeout_dur: Duration,
    ) -> Result<String, String>;
}

pub struct CliMorseRunner;

fn build_morse_command(args: &[String]) -> tokio::process::Command {
    if let Ok(bin) = std::env::var("MORSE_BIN")
        && !bin.trim().is_empty()
    {
        let mut cmd = tokio::process::Command::new(bin.trim());
        cmd.args(args);
        return cmd;
    }

    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let entry_js = Path::new(&appdata)
                .join("npm")
                .join("node_modules")
                .join("@arcadiasystems")
                .join("morse-cli")
                .join("dist")
                .join("index.js");
            if entry_js.exists() {
                let mut cmd = tokio::process::Command::new("node");
                cmd.arg(entry_js).args(args);
                return cmd;
            }
        }
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.args(["/C", "morse"]).args(args);
        cmd
    }

    #[cfg(not(windows))]
    {
        let mut cmd = tokio::process::Command::new("morse");
        cmd.args(args);
        cmd
    }
}

#[async_trait]
impl MorseRunner for CliMorseRunner {
    async fn run_entry_add(
        &self,
        args: Vec<String>,
        timeout_dur: Duration,
    ) -> Result<String, String> {
        let fut = build_morse_command(&args).output();
        let output = timeout(timeout_dur, fut)
            .await
            .map_err(|_| "Morse CLI timed out".to_string())?
            .map_err(|e| format!("Failed to spawn morse CLI: {e}"))?;

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if !output.status.success() {
            let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
            let err_out = if stderr.trim().is_empty() {
                strip_ansi(&stdout)
            } else {
                stderr
            };
            return Err(format!(
                "Morse CLI exited with {}: {}",
                output.status,
                err_out.trim()
            ));
        }
        Ok(stdout)
    }
}

struct TempFileGuard {
    path: PathBuf,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone)]
pub struct RecordProofInput {
    pub market_id: u64,
    pub slug: String,
    pub proof_type: u8,
    pub payload: serde_json::Value,
    pub anchor_onchain: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordProofResult {
    pub market_id: String,
    pub slug: String,
    pub collection: String,
    pub proof_type: u8,
    pub sha256_hash: String,
    pub bytes_length: usize,
    pub entry_id: String,
    pub sui_tx_digest: Option<String>,
    pub walrus_blob_id: String,
    pub walrus_view_url: String,
    pub anchor: Option<AnchorReceipt>,
}

struct QueuedJob {
    input: RecordProofInput,
    tx: oneshot::Sender<Result<RecordProofResult, String>>,
}

/// Asynchronous FIFO Walrus/Morse proof logger (prevents Sui object lock races).
#[derive(Clone)]
pub struct MorseProofService {
    sender: mpsc::Sender<QueuedJob>,
    pending_count: Arc<AtomicUsize>,
}

impl MorseProofService {
    pub fn new(
        pub_slug: String,
        tmp_dir: PathBuf,
        max_retries: usize,
        retry_delay: Duration,
        exec_timeout: Duration,
        runner: Arc<dyn MorseRunner>,
    ) -> Self {
        let (sender, mut receiver) = mpsc::channel::<QueuedJob>(256);
        let pending_count = Arc::new(AtomicUsize::new(0));
        let pending_worker = Arc::clone(&pending_count);

        tokio::spawn(async move {
            while let Some(job) = receiver.recv().await {
                let res = process_job(
                    &job.input,
                    &pub_slug,
                    &tmp_dir,
                    max_retries,
                    retry_delay,
                    exec_timeout,
                    runner.as_ref(),
                )
                .await;
                pending_worker.fetch_sub(1, Ordering::SeqCst);
                let _ = job.tx.send(res);
            }
        });

        Self {
            sender,
            pending_count,
        }
    }

    pub fn from_env() -> Self {
        let pub_slug = std::env::var("MORSE_PUB_SLUG").unwrap_or_else(|_| "puls-market".into());
        Self::new(
            pub_slug,
            std::env::temp_dir(),
            2,
            Duration::from_millis(500),
            Duration::from_secs(60),
            Arc::new(CliMorseRunner),
        )
    }

    pub fn pending_count(&self) -> usize {
        self.pending_count.load(Ordering::SeqCst)
    }

    pub async fn record_proof(&self, input: RecordProofInput) -> Result<RecordProofResult, String> {
        if input.proof_type != PROOF_TYPE_AI_TRADE_RECEIPT
            && input.proof_type != PROOF_TYPE_MARKET_RESOLUTION
        {
            return Err("proofType must be 1 (AI_TRADE_RECEIPT) or 2 (MARKET_RESOLUTION)".into());
        }
        validate_slug(&input.slug, "slug")?;

        let (tx, rx) = oneshot::channel();
        self.pending_count.fetch_add(1, Ordering::SeqCst);

        if self.sender.send(QueuedJob { input, tx }).await.is_err() {
            self.pending_count.fetch_sub(1, Ordering::SeqCst);
            return Err("Morse FIFO worker channel closed".into());
        }

        rx.await
            .map_err(|_| "Morse FIFO worker dropped job".to_string())?
    }
}

async fn process_job(
    input: &RecordProofInput,
    pub_slug: &str,
    tmp_dir: &Path,
    max_retries: usize,
    retry_delay: Duration,
    exec_timeout: Duration,
    runner: &dyn MorseRunner,
) -> Result<RecordProofResult, String> {
    validate_slug(pub_slug, "MORSE_PUB_SLUG")?;
    let collection = if input.proof_type == PROOF_TYPE_MARKET_RESOLUTION {
        COLLECTION_RESOLUTIONS
    } else {
        COLLECTION_TRADE_PROOFS
    };

    let json_string = serde_json::to_string_pretty(&input.payload)
        .map_err(|e| format!("Failed to serialize proof JSON: {e}"))?;
    let raw_bytes = json_string.as_bytes();

    let mut hasher = Sha256::new();
    hasher.update(raw_bytes);
    let sha256_hash = format!("0x{}", hex::encode(hasher.finalize()));

    let morse_out = write_to_morse_with_retry(
        &input.slug,
        pub_slug,
        collection,
        raw_bytes,
        tmp_dir,
        max_retries,
        retry_delay,
        exec_timeout,
        runner,
    )
    .await?;

    let anchor = if input.anchor_onchain {
        match arc::anchor_walrus_proof_onchain(
            input.market_id,
            &sha256_hash,
            &morse_out.entry_id,
            &morse_out.walrus_blob_id,
            input.proof_type,
        )
        .await
        {
            Ok(a) => Some(a),
            Err(e) => {
                if !e.contains("0xa0094ce3") && !e.contains("AlreadyAnchored") {
                    warn!("[morse] on-chain anchor skipped after Walrus upload: {e}");
                }
                None
            }
        }
    } else {
        None
    };

    Ok(RecordProofResult {
        market_id: input.market_id.to_string(),
        slug: input.slug.clone(),
        collection: collection.to_string(),
        proof_type: input.proof_type,
        sha256_hash,
        bytes_length: raw_bytes.len(),
        entry_id: morse_out.entry_id,
        sui_tx_digest: morse_out.sui_tx_digest,
        walrus_blob_id: morse_out.walrus_blob_id,
        walrus_view_url: morse_out.walrus_view_url,
        anchor,
    })
}

#[allow(clippy::too_many_arguments)]
async fn write_to_morse_with_retry(
    slug: &str,
    pub_slug: &str,
    collection: &str,
    raw_bytes: &[u8],
    tmp_dir: &Path,
    max_retries: usize,
    retry_delay: Duration,
    exec_timeout: Duration,
    runner: &dyn MorseRunner,
) -> Result<MorseOutput, String> {
    let mut last_err = None;
    for attempt in 0..=max_retries {
        match exec_morse_once(
            slug,
            pub_slug,
            collection,
            raw_bytes,
            tmp_dir,
            exec_timeout,
            runner,
        )
        .await
        {
            Ok(out) => return Ok(out),
            Err(err) => {
                last_err = Some(err);
                if attempt < max_retries && !retry_delay.is_zero() {
                    let factor = 1u32.checked_shl(attempt as u32).unwrap_or(16);
                    tokio::time::sleep(retry_delay * factor).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "Morse write failed".to_string()))
}

async fn exec_morse_once(
    slug: &str,
    pub_slug: &str,
    collection: &str,
    raw_bytes: &[u8],
    tmp_dir: &Path,
    exec_timeout: Duration,
    runner: &dyn MorseRunner,
) -> Result<MorseOutput, String> {
    let tmp_path = tmp_dir.join(format!("puls-proof-{}.json", Uuid::new_v4()));
    tokio::fs::write(&tmp_path, raw_bytes)
        .await
        .map_err(|e| format!("Failed to write temp proof file: {e}"))?;

    let _guard = TempFileGuard {
        path: tmp_path.clone(),
    };

    let tmp_str = tmp_path
        .to_str()
        .ok_or_else(|| "Non-UTF8 temp path".to_string())?
        .to_string();

    let epochs = std::env::var("MORSE_EPOCHS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| "5".to_string());

    let relay = std::env::var("MORSE_WALRUS_UPLOAD_RELAY")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "auto".to_string());

    let mut args = vec!["--json".to_string()];
    if !relay.is_empty()
        && !relay.eq_ignore_ascii_case("none")
        && !relay.eq_ignore_ascii_case("direct")
    {
        args.push("--upload-relay".to_string());
        args.push(relay);
    }
    args.extend([
        "entry".to_string(),
        "add".to_string(),
        slug.to_string(),
        "--file".to_string(),
        tmp_str,
        "-P".to_string(),
        pub_slug.to_string(),
        "-C".to_string(),
        collection.to_string(),
        "--epochs".to_string(),
        epochs,
    ]);

    let stdout = runner.run_entry_add(args, exec_timeout).await?;
    parse_morse_stdout(&stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct MockRunner;

    #[async_trait]
    impl MorseRunner for MockRunner {
        async fn run_entry_add(
            &self,
            args: Vec<String>,
            _timeout_dur: Duration,
        ) -> Result<String, String> {
            assert!(args.contains(&"entry".to_string()));
            assert!(args.contains(&"add".to_string()));
            Ok(json!({
                "entryId": "0xentry_test_01",
                "suiTxDigest": "5xDigestMock",
                "walrusBlobId": "blob_walrus_mock_12345"
            })
            .to_string())
        }
    }

    #[test]
    fn parses_ansi_text_and_rejects_bad_slug() {
        let raw = "\x1b[32mentryId=0xabc123\x1b[0m\nwalrusBlobId=blob_987654321\n";
        let out = parse_morse_stdout(raw).expect("parse text stdout");
        assert_eq!(out.entry_id, "0xabc123");
        assert_eq!(out.walrus_blob_id, "blob_987654321");
        assert!(validate_slug("btc-150k-2026", "slug").is_ok());
        assert!(validate_slug("../etc/passwd", "slug").is_err());
    }

    #[test]
    fn parses_real_morse_cli_json_and_human_formats() {
        let real_json = r#"{"network":"testnet","digest":"7xRealSuiDigest999","gasUsedMist":"1200000","entryId":0,"revisionId":0,"blobObjectId":"0xobj1","blobId":"0iKeiiRealWalrusBlob123","viewUrl":"https://aggregator.walrus-testnet.walrus.space/v1/blobs/0iKeiiRealWalrusBlob123"}"#;
        let out = parse_morse_stdout(real_json).expect("parse real cli json");
        assert_eq!(out.entry_id, "0");
        assert_eq!(out.sui_tx_digest.as_deref(), Some("7xRealSuiDigest999"));
        assert_eq!(out.walrus_blob_id, "0iKeiiRealWalrusBlob123");

        let real_human = "Added entry #4 \"demo-bet-1\". (tx: D9YfjkRealDigest)\n  view: https://aggregator.walrus-testnet.walrus.space/v1/blobs/BlobFromUrl999";
        let out2 = parse_morse_stdout(real_human).expect("parse real cli text");
        assert_eq!(out2.entry_id, "4");
        assert_eq!(out2.sui_tx_digest.as_deref(), Some("D9YfjkRealDigest"));
        assert_eq!(out2.walrus_blob_id, "BlobFromUrl999");
    }

    #[tokio::test]
    async fn fifo_service_computes_sha256_and_records_proof() {
        let svc = MorseProofService::new(
            "puls-market".into(),
            std::env::temp_dir(),
            0,
            Duration::from_millis(1),
            Duration::from_secs(5),
            Arc::new(MockRunner),
        );
        let res = svc
            .record_proof(RecordProofInput {
                market_id: 42,
                slug: "btc-demo-bet".into(),
                proof_type: PROOF_TYPE_AI_TRADE_RECEIPT,
                payload: json!({ "side": "YES", "amountUsdc": "1.00" }),
                anchor_onchain: false,
            })
            .await
            .expect("record proof");
        assert!(res.sha256_hash.starts_with("0x"));
        assert_eq!(res.sha256_hash.len(), 66);
        assert_eq!(res.entry_id, "0xentry_test_01");
        assert_eq!(res.walrus_blob_id, "blob_walrus_mock_12345");
    }
}
