use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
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
                format!("{}/{walrus_blob_id}", aggregator_base())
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
                    "{}/{bid}", aggregator_base()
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

/// Базовый URL агрегатора Walrus под текущую сеть.
///
/// Явный `WALRUS_AGGREGATOR_BASE` перекрывает всё; иначе выбирается по `MORSE_NETWORK`,
/// чтобы переключение сети не требовало пересборки.
pub fn aggregator_base() -> String {
    if let Ok(v) = std::env::var("WALRUS_AGGREGATOR_BASE") {
        let t = v.trim().trim_end_matches('/').to_string();
        if !t.is_empty() {
            return t;
        }
    }
    let net = std::env::var("MORSE_NETWORK").unwrap_or_else(|_| "testnet".to_string());
    if net.trim().eq_ignore_ascii_case("mainnet") {
        "https://aggregator.walrus-mainnet.walrus.space/v1/blobs".to_string()
    } else {
        "https://aggregator.walrus-testnet.walrus.space/v1/blobs".to_string()
    }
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

static MORSE_COOLDOWN_UNTIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn is_in_cooldown() -> bool {
    MORSE_COOLDOWN_UNTIL_MS.load(Ordering::Relaxed) > now_epoch_ms()
}

pub fn clear_cooldown() {
    MORSE_COOLDOWN_UNTIL_MS.store(0, Ordering::Relaxed);
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[async_trait]
impl MorseRunner for CliMorseRunner {
    async fn run_entry_add(
        &self,
        args: Vec<String>,
        timeout_dur: Duration,
    ) -> Result<String, String> {
        let now = now_epoch_ms();
        let until = MORSE_COOLDOWN_UNTIL_MS.load(Ordering::Relaxed);
        if until > now {
            return Err(
                "Morse CLI paused (insufficient WAL/SUI balance cooldown active)".to_string(),
            );
        }

        let mut command = build_morse_command(&args);
        command.kill_on_drop(true);
        let fut = command.output();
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
            if err_out.contains("Insufficient balance") {
                // Pause spawning Node.js morse-cli for 10 minutes until wallet is topped up.
                MORSE_COOLDOWN_UNTIL_MS.store(now + 600_000, Ordering::Relaxed);
                warn!("[morse] Insufficient WAL/SUI balance — pausing Morse CLI uploads for 10m and triggering auto-faucet");
                let http = http_reqwest::Client::builder()
                    .timeout(Duration::from_secs(30))
                    .build()
                    .unwrap_or_else(|_| http_reqwest::Client::new());
                crate::sui_faucet::trigger_topup_now(http);
            }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Clone, Serialize, Deserialize)]
struct ProofJournal {
    input: RecordProofInput,
    // A process interruption after submission is ambiguous: never automatically replay it.
    state: String,
    result: Option<RecordProofResult>,
    error: Option<String>,
}

struct QueuedJob {
    journal: ProofJournal,
    path: PathBuf,
    tx: tokio::sync::watch::Sender<Option<Result<RecordProofResult, String>>>,
}

type ProofWaiters = Arc<tokio::sync::Mutex<std::collections::HashMap<String,
    tokio::sync::watch::Receiver<Option<Result<RecordProofResult, String>>>>>>;

async fn save_journal(path: &Path, journal: &ProofJournal) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let bytes = serde_json::to_vec(journal).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("new");
    let mut file = tokio::fs::File::create(&tmp).await.map_err(|e| e.to_string())?;
    file.write_all(&bytes).await.map_err(|e| e.to_string())?;
    file.sync_all().await.map_err(|e| e.to_string())?;
    tokio::fs::rename(&tmp, path).await.map_err(|e| e.to_string())?;
    // Directory fsync makes renames durable on Unix; Windows does not allow
    // opening directories as ordinary files. The journal file is flushed above.
    #[cfg(unix)]
    {
        let dir = tokio::fs::File::open(path.parent().ok_or("journal has no parent")?).await
            .map_err(|e| e.to_string())?;
        dir.sync_all().await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Asynchronous FIFO Walrus/Morse proof logger (prevents Sui object lock races).
#[derive(Clone)]
pub struct MorseProofService {
    sender: mpsc::Sender<QueuedJob>,
    pending_count: Arc<AtomicUsize>,
    journal_dir: PathBuf,
    waiters: ProofWaiters,
    ready: tokio::sync::watch::Receiver<bool>,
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
        let (sender, receiver) = mpsc::channel::<QueuedJob>(256);
        let pending_count = Arc::new(AtomicUsize::new(0));
        let pending_worker = Arc::clone(&pending_count);

        let journal_dir = tmp_dir.join("puls-morse-journal");
        let waiters: ProofWaiters = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let worker_waiters = Arc::clone(&waiters);
        let (ready_tx, ready) = tokio::sync::watch::channel(false);
        // One wallet, one mutation at a time: parallel CLI processes race Sui objects.
        tokio::spawn(async move {
            let mut receiver = receiver;
            let mut recovery = std::collections::VecDeque::new();
            if let Ok(mut entries) = tokio::fs::read_dir(tmp_dir.join("puls-morse-journal")).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    if entry.path().extension().and_then(|s| s.to_str()) != Some("json") { continue; }
                    if let Ok(bytes) = tokio::fs::read(entry.path()).await
                        && let Ok(journal) = serde_json::from_slice::<ProofJournal>(&bytes)
                        && journal.state == "queued" && recovery.len() < 4096 {
                        let (tx, _) = tokio::sync::watch::channel(None);
                        pending_worker.fetch_add(1, Ordering::SeqCst);
                        recovery.push_back(QueuedJob { journal, path: entry.path(), tx });
                    }
                }
            }
            let _ = ready_tx.send(true);
            loop {
                let next = match recovery.pop_front() { Some(job) => Some(job), None => receiver.recv().await };
                let Some(mut job) = next else { break };
                job.journal.state = "submitted".into();
                let res = match save_journal(&job.path, &job.journal).await {
                    Err(e) => Err(format!("journal unavailable before submission: {e}")),
                    Ok(()) => process_job(&job.journal.input, &pub_slug, &tmp_dir,
                        max_retries, retry_delay, exec_timeout, runner.as_ref()).await,
                };
                match &res {
                    Ok(receipt) => {
                        job.journal.state = "completed".into();
                        job.journal.result = Some(receipt.clone());
                    }
                    Err(e) => {
                        job.journal.state = "needs_reconciliation".into();
                        job.journal.error = Some(e.clone());
                    }
                }
                // Keep the result in the live waiter if disk persistence fails. Never resubmit.
                if let Err(e) = save_journal(&job.path, &job.journal).await {
                    warn!("[morse] receipt journal persistence failed: {e}");
                } else {
                    worker_waiters.lock().await.remove(&job.journal.input.slug);
                }
                pending_worker.fetch_sub(1, Ordering::SeqCst);
                let _ = job.tx.send(res.into());
            }
        });

        Self { sender, pending_count, journal_dir, waiters, ready }
    }

    pub fn from_env() -> Self {
        let pub_slug = std::env::var("MORSE_PUB_SLUG").unwrap_or_else(|_| "puls-market".into());
        let exec_timeout = std::env::var("MORSE_EXEC_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(25);
        let max_retries = std::env::var("MORSE_MAX_RETRIES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(1);
        Self::new(
            pub_slug,
            PathBuf::from("/opt/puls-backend/data/morse"),
            max_retries,
            Duration::from_millis(400),
            Duration::from_secs(exec_timeout),
            Arc::new(CliMorseRunner),
        )
    }

    pub async fn completed_proof(&self, slug: &str) -> Option<RecordProofResult> {
        validate_slug(slug, "slug").ok()?;
        let bytes = tokio::fs::read(self.journal_dir.join(format!("{slug}.json"))).await.ok()?;
        serde_json::from_slice::<ProofJournal>(&bytes).ok()?.result
    }

    pub fn pending_count(&self) -> usize {
        self.pending_count.load(Ordering::SeqCst)
    }

    /// Queue a proof and wait at most `budget` for the worker to finish it.
    /// The deadline bounds caller waiting, not accepted work. Receipts are journaled
    /// before delivery; retries with the same slug never submit another transaction.
    pub async fn record_proof_with_budget(
        &self,
        input: RecordProofInput,
        budget: Duration,
    ) -> Result<RecordProofResult, String> {
        if input.proof_type != PROOF_TYPE_AI_TRADE_RECEIPT
            && input.proof_type != PROOF_TYPE_MARKET_RESOLUTION
        {
            return Err("proofType must be 1 (AI_TRADE_RECEIPT) or 2 (MARKET_RESOLUTION)".into());
        }
        validate_slug(&input.slug, "slug")?;

        let deadline = tokio::time::Instant::now() + budget;
        tokio::time::timeout_at(deadline, async {
            let mut ready = self.ready.clone();
            while !*ready.borrow() { ready.changed().await.map_err(|_| "Morse recovery stopped".to_string())?; }
            let mut waiters = self.waiters.lock().await;
            let mut rx = if let Some(rx) = waiters.get(&input.slug) {
                rx.clone()
            } else {
                tokio::fs::create_dir_all(&self.journal_dir).await.map_err(|e| e.to_string())?;
                let path = self.journal_dir.join(format!("{}.json", input.slug));
                if let Ok(bytes) = tokio::fs::read(&path).await {
                    let journal: ProofJournal = serde_json::from_slice(&bytes)
                        .map_err(|e| format!("invalid proof journal; refusing replay: {e}"))?;
                    if serde_json::to_value(&journal.input).ok() != serde_json::to_value(&input).ok() {
                        return Err("proof slug already used for different input".into());
                    }
                    if let Some(result) = journal.result { return Ok(result); }
                    if journal.state == "queued" || journal.state == "submitted" {
                        // Recovery owns queued work. Wait for its durable result, never replay here.
                        loop {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            let bytes = tokio::fs::read(&path).await.map_err(|e| e.to_string())?;
                            let current: ProofJournal = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                            if let Some(result) = current.result { return Ok(result); }
                            if current.state == "needs_reconciliation" { break; }
                        }
                    }
                    return Err("proof submission requires reconciliation; refusing duplicate transaction".into());
                }
                // Reserve capacity BEFORE accepting durable work; no unbounded blocked senders.
                let permit = self.sender.try_reserve().map_err(|_| "Morse queue full or closed".to_string())?;
                let mut entries = tokio::fs::read_dir(&self.journal_dir).await.map_err(|e| e.to_string())?;
                let mut count = 0;
                while entries.next_entry().await.map_err(|e| e.to_string())?.is_some() {
                    count += 1;
                    if count >= 4096 { return Err("Morse journal capacity reached; archive reconciled receipts before accepting work".into()); }
                }
                let journal = ProofJournal { input: input.clone(), state: "queued".into(), result: None, error: None };
                save_journal(&path, &journal).await?;
                let (tx, rx) = tokio::sync::watch::channel(None);
                waiters.insert(input.slug.clone(), rx.clone());
                self.pending_count.fetch_add(1, Ordering::SeqCst);
                permit.send(QueuedJob { journal, path, tx });
                rx
            };
            drop(waiters);
            loop {
                if let Some(result) = rx.borrow().clone() { return result; }
                rx.changed().await.map_err(|_| "Morse worker dropped the job".to_string())?;
            }
        }).await.map_err(|_| format!("anchor budget of {}s exceeded; receipt retained in durable journal", budget.as_secs()))?
    }

    pub async fn record_proof(&self, input: RecordProofInput) -> Result<RecordProofResult, String> {
        let budget = std::env::var("MORSE_CLIENT_BUDGET_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|n| *n > 0)
            .map(Duration::from_secs)
            .unwrap_or_else(|| Duration::from_secs(90));
        self.record_proof_with_budget(input, budget).await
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
                // Only failures proven to precede process creation are safe to replay.
                let no_retry = !err.starts_with("Failed to spawn morse CLI:");
                last_err = Some(err);
                if no_retry {
                    break;
                }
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

    struct SlowRunner {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl MorseRunner for SlowRunner {
        async fn run_entry_add(&self, _args: Vec<String>, _timeout: Duration) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok(json!({"entryId": "late-entry", "walrusBlobId": "late-blob"}).to_string())
        }
    }

    #[tokio::test]
    async fn budget_timeout_retains_receipt_without_resubmitting() {
        let dir = std::env::temp_dir().join(format!("morse-regression-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let runner = Arc::new(SlowRunner { calls: AtomicUsize::new(0) });
        let svc = MorseProofService::new("puls-market".into(), dir.clone(), 0,
            Duration::ZERO, Duration::from_secs(1), runner.clone());
        let input = RecordProofInput { market_id: 1, slug: "late-proof".into(),
            proof_type: PROOF_TYPE_AI_TRADE_RECEIPT, payload: json!({"receipt": 1}), anchor_onchain: false };
        assert!(svc.record_proof_with_budget(input.clone(), Duration::from_millis(10)).await.is_err());
        tokio::time::sleep(Duration::from_millis(120)).await;
        let receipt = svc.record_proof_with_budget(input, Duration::from_secs(1)).await.unwrap();
        assert_eq!(receipt.entry_id, "late-entry");
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1, "timeout must not discard a completed receipt and resubmit a transaction");
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn queued_journal_recovers_after_restart() {
        let dir = std::env::temp_dir().join(format!("morse-recovery-{}", Uuid::new_v4()));
        let journal_dir = dir.join("puls-morse-journal");
        tokio::fs::create_dir_all(&journal_dir).await.unwrap();
        let input = RecordProofInput { market_id: 1, slug: "recovered-proof".into(), proof_type: 1,
            payload: json!({"receipt": 2}), anchor_onchain: false };
        save_journal(&journal_dir.join("recovered-proof.json"), &ProofJournal {
            input: input.clone(), state: "queued".into(), result: None, error: None,
        }).await.unwrap();
        let svc = MorseProofService::new("puls-market".into(), dir.clone(), 0,
            Duration::ZERO, Duration::from_secs(1), Arc::new(MockRunner));
        let result = svc.record_proof_with_budget(input, Duration::from_secs(2)).await;
        assert!(result.is_ok(), "safely queued durable proof must recover: {result:?}");
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    struct AmbiguousRunner(AtomicUsize);
    #[async_trait]
    impl MorseRunner for AmbiguousRunner {
        async fn run_entry_add(&self, _: Vec<String>, _: Duration) -> Result<String, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err("Morse CLI timed out".into())
        }
    }

    #[tokio::test]
    async fn ambiguous_submission_is_not_retried() {
        let runner = AmbiguousRunner(AtomicUsize::new(0));
        let _ = write_to_morse_with_retry("ambiguous", "puls-market", COLLECTION_TRADE_PROOFS,
            b"{}", &std::env::temp_dir(), 3, Duration::ZERO, Duration::from_secs(1), &runner).await;
        assert_eq!(runner.0.load(Ordering::SeqCst), 1, "a timeout can occur after transaction submission");
    }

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
