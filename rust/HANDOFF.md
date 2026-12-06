# Handoff — Pure Rust Backend Complete (`app lift` Passed)

- **Migration Plan:** [MAP.md](MAP.md)
- **Port Map:** [PORT_MAP.md](PORT_MAP.md)
- **ADRs:** [DECISIONS.md](DECISIONS.md) (ADR-001 through ADR-012)
- **Glossary:** [GLOSSARY.md](GLOSSARY.md)
- **Bindings & Decisions:** [obligations-bindings.toml](obligations-bindings.toml), [obligations-decisions.toml](obligations-decisions.toml)
- **Replay Report:** [app-cases/replay-report.md](app-cases/replay-report.md)

## Final Lifted State
- **Pure Release Binary:** `puls_backend/rust/app/target/release/server.exe` (~17.5 MB LTO; zero Node.js proxy/fallback; `original.rs` and 49 generated bridge files removed by `rust-anything app lift`).
- **Self-Contained Assets:** OpenAPI JSON specs and Alpha Markdown signals are embedded via `include_str!("../assets/...")` inside `rust/app/assets/`, removing runtime dependency on the JS repository directory.
- **Built-in Ops CLI (`ops.rs`):** Replaces `scripts/{cleanup_stale_markets,topup_agents,sync_agent_claims,agent-loop}.mjs` via `server ops cleanup-markets [--execute]`, `server ops topup-agents [--once] [--dry-run]`, `server ops sync-claims`, and `server ops swarm-tick`.
- **Deploy & CI Ready:** [Dockerfile](file:///c:/Users/User/Documents/AI%20projects/Puls/puls_backend/Dockerfile), [.dockerignore](file:///c:/Users/User/Documents/AI%20projects/Puls/puls_backend/.dockerignore), [Procfile](file:///c:/Users/User/Documents/AI%20projects/Puls/puls_backend/Procfile), [start.sh](file:///c:/Users/User/Documents/AI%20projects/Puls/puls_backend/start.sh), and [.github/workflows/ci.yml](file:///c:/Users/User/Documents/AI%20projects/Puls/puls_backend/.github/workflows/ci.yml).
- **Checks (Post-Lift + Release):**
  - `cargo fmt` + `cargo clippy --all-targets -- -D warnings` — **0 warnings** (`6/6` Wave 1 crates + `rust/app`).
  - `cargo test`: `rust/app` **`18/18` passed**; all 6 Wave 1 pure crates **`2/2` passed each**.
  - `rust-anything app replay . --build "rust/app/target/release/server.exe"` — **`97/97 cases passed`**, **`Fallback rate: 0.0% (0/97)`** (verified offline with `.env` temporarily held aside).
  - **Live `.env` Verification (Release, `WORKER_SPLIT=true`, `DYNO=web.1`):** Aiven Postgres `db.ok: true` (`1988` markets, `37` wallets, `24` signals, `5000` trades hydrated; `notifications.body` & `wallets` queries matched live schema), Aiven Valkey `PONG` (`98ms` latency; `default-features = false` on `redis` removes Windows `keep-alive` socket reset), Aiven OpenSearch `status: green` + `/api/search`, Alchemy Arc Testnet RPC (`blockNumber: 75881004`, `treasuryUsdc: 8372.433272`), live agent/market/x402/stream endpoints returning `200`, and `ops topup-agents --once --dry-run` + `ops cleanup-markets` dry-run succeeding with zero SQL errors. `.env` stays untracked and git-ignored via `.gitignore`.

## Running Standalone
```powershell
cd "c:\Users\User\Documents\AI projects\Puls\puls_backend"
cargo build --release --manifest-path "rust\app\Cargo.toml"
.\rust\app\target\release\server.exe
```
Or debug build already built at `puls_backend\rust\app\target\debug\server.exe` (reads `.env` via `dotenvy::dotenv()` and honors `PORT`, `WORKER_SPLIT`, `DATABASE_URL`, `REDIS_URL`/`VALKEY_URL`, etc.).
