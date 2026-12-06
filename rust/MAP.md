# Migration Map — `puls_backend`

- **Decisions:** [DECISIONS.md](DECISIONS.md) (ADR-001 through ADR-012)
- **Glossary:** [GLOSSARY.md](GLOSSARY.md)
- **Dependency Research:** [research/dependencies.md](research/dependencies.md)
- **Handoff:** [HANDOFF.md](HANDOFF.md)
- **Status:** **LIFTED & PRODUCTION-READY — Standalone Pure Rust Binary** (`rust/app/target/release/server.exe`, ~17.5 MB LTO) replacing `server.js`, `lib/*`, and core `scripts/*` ops utilities; deploy configs (`Dockerfile`, `Procfile`, `start.sh`, `.github/workflows/ci.yml`) switched to Rust.

## Waves & Units

### Phase 0: Recording & Front Door — DONE
- [x] `app record` (30 HTTP inputs with normalizers in `rust/app-cases/http`) -> `app replay` 30/30 (100%)
- [x] `app front-door` (`rust/app` Axum proxy over `server.js`) -> built cleanly

### Wave 1: Pure Core, Math, Accounting & Bazaar — DONE
- [x] `lib/kelly.js` (`rust/kelly-wasm-rs`: `computeKellySize`) — **gate passed** (`21/21` cases match, `100%` line coverage)
- [x] `lib/agent_chat_helpers.js` (`rust/agent-chat-helpers-rs`: `resolvePositionalMarket`, `resolvePositionalSignal`) — **gate passed** (`352/352` cases match, `100%` line coverage)
- [x] `lib/agent_reputation.js` (`rust/agent-reputation-rs`: `scoreForDuel`, `scoreForSignal`, `reviewKey`, `candidateUserIds`, `reputationsToList`) — **gate passed** (`273/273` cases match)
- [x] `lib/payments.js` (`rust/payments-rs`: `splitTakeRate`, `annotatePayment`) — **gate passed** (`1240/1240` cases match)
- [x] `lib/streaming_agent.js` (`rust/streaming-agent-rs`: `decideStream`, `decideContinue`) — **gate passed** (`126/126` cases match)
- [x] `lib/bazaar.js` (`rust/bazaar-rs`: `bazaarCatalog` + `search_bazaar_json` + `bazaar_service_by_id`) — **gate passed** (`15/15` cases match), **wired into `rust/app`** (`GET /api/bazaar`, `GET /api/bazaar/search`, `GET /api/bazaar/{id}`)

### Wave 2: Infrastructure, Auth, Markets, Trading, Circle SCA, x402, Realtime — DONE
- [x] Express global middleware (`express_helpers.rs`: `generalLimiter` 300/min, `rpc` 120/min, `x-request-id`, `Cache-Control`, 30s/60s timeouts, CORS, `v8_num`, `ecma262_reorder`)
- [x] Auth (`auth.rs`: `pulsSessionSecret`, HS256 `signPulsDirectToken` / `verifyPulsDirectToken`, JWKS `RS256`/`ES256` `verifySupabaseJwt`, `pk_live_` API keys, `require_verified_user`, `is_admin`) — **7/7 unit tests pass**
- [x] DB & Cache (`db.rs` `sqlx::PgPool` + `cache.rs` `PulsCache` / `TtlCache` / `ValkeyCache` via `redis` crate with L1 fallback)
- [x] Core, Gateway, OpenAPI, Health, Alpha (`routes_core.rs` + `bazaar-rs`)
- [x] Circle W3S + Arc EVM (`circle.rs`: `reqwest` + `rsa` OAEP SHA-256 + `ring` P-256 ECDSA webhooks, **3/3 unit tests pass**; `arc.rs`: `alloy` RPC failover + contracts)
- [x] x402 & Paywall (`x402.rs`: `PAYMENT-REQUIRED`/`PAYMENT-RESPONSE` + `gateway-api-testnet.circle.com`, `/api/alpha/*`, `/api/lepton/*`, `/api/oracle/*`, `/api/agents/duels`)
- [x] Trading, Markets, Portfolio, Profile, Webhooks (`routes_trade.rs`: `/api/rpc-proxy`, `/api/wallet/*`, `/api/markets`, `/api/market/*`, `/api/trade/*`, `/api/portfolio`, `/api/stats`, `/api/live`, `/api/economy/feed`, `/api/leaderboard`, `/api/og/market.svg`)
- [x] Social & Realtime (`routes_social.rs`: blog, tips, comments, support, referrals, creator signals, copytrade, streams, points/quests, notifications, invest, oracle panel/ask, agent feed/house/pnl/reputation; `realtime.rs`: `socketioxide` v4 Socket.IO + `/ws` WS + SSE)
- [x] Wave 2 Equivalence Check (`app replay`): **50/50 cases passed**, fallback rate dropped from **83.3% -> 2.0% (`1/50`)**

### Wave 3: Upgraded AI Agent Swarm, Walrus/Morse & Lift — DONE
- [x] `research.rs`: `lib/agent_research.js` + `lib/crypto_oracle.js` + **Upgraded AI Engine** (`calibrate_brier_probability` Brier-score shrinkage + `assess_lmsr_price_impact` log-sum-exp slippage guard)
- [x] `morse.rs` & `arc.rs`: `MorseProofService` (async FIFO worker + SHA-256 digest + ANSI strip) + `IPulsWalrusRegistry.anchorProof` / `getMarketProofs` + `ILMSRMarket.buyYes` / `buyNo` 6-decimal USDC
- [x] `routes_agent.rs`: `/api/walrus/blob/{blob_id}`, `/api/proofs/{market_id}`, `/api/demo/run-agent-bet`, `/api/agent/{start,status,deposit,withdraw,chat}` (wiring `kelly-wasm-rs` + `agent-chat-helpers-rs`), `/api/copilot/chat`, `/api/agents/chat`, `/api/agents/swarm/{log,feed}`, `/api/agent/director*`, `/api/agent/strategy`, `/api/auth/google*`, `/api/copy/{followers,status}`, `/api/markets/news-candidates`, `/api/messages*`, `/api/notifications*`, `/api/opensearch/status`, `/api/search`, `/api/quests/claim`, `/api/redis/status`, `/api/refresh-leaderboard`, `/api/streams/{config,history,live,stats/summary}`, `/api/swap*`
- [x] `workers.rs`: Upgraded AI Agent Swarm loop (`run_one_swarm_cycle`, `evaluate_upgraded_trade_decision`), `sweep_pending_limit_orders`, `spawn_background_workers` gated by `background_enabled()` (`TRADE_COMPLETE`, `MARKET_RESOLVED` -> `record_brier_sample`)
- [x] Verification: `cargo clippy --all-targets -- -D warnings` (0 warnings), `cargo test` (`15/15` unit tests pass), `app replay` **`97/97 cases passed`** with **`Fallback rate: 0.0% (0/97)`**
- [x] `obligations` review (`obligations-bindings.toml` for 6 exercised 200 routes, user-approved `ADR-007`..`ADR-012` waive/attest, `obligations --check` exit 0) & `rust-anything app lift puls_backend` **PASSED** (49 generated bridge files removed; `97/97` cases pass on pure binary with `server.js` hidden, `0.0%` fallback; `6/6` unit crates `clippy` + `cargo test` green)

### Post-Lift: Live Verification, Ops CLI & Deployment — DONE
- [x] TLS & Live fixes: explicit `rustls::crypto::aws_lc_rs::default_provider().install_default()` in `main.rs`, `redis` `default-features = false` (drops Windows-hostile `keep-alive` `socket2` probe) with `tls-rustls-webpki-roots` + `disable-client-setinfo` in `Cargo.toml`/`cache.rs`, OpenSearch Basic Auth & health endpoint in `routes_agent.rs`, live Postgres schema parity (`notifications.body` and `wallets` without `address` column in `circle.rs`, `ops.rs`, `workers.rs`, `routes_core.rs`, `routes_social.rs`), and accurate `db.configured` flag in `/health/deep`
- [x] Native Rust Ops CLI (`ops.rs`, wired at `server ops <cmd>`): `cleanup-markets [--execute]`, `topup-agents [--once] [--dry-run]`, `sync-claims`, `swarm-tick` (backed by `arc::resolve_market_onchain` and `arc::send_treasury_memo_transfer`)
- [x] Deployment & CI switched to pure Rust: multi-stage `Dockerfile`, `.dockerignore`, `Procfile`, `start.sh`, and `.github/workflows/ci.yml` (`fmt`, `clippy -- -D warnings`, `cargo test` across all 7 crates, release build)
- [x] Final Release Verification: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` (0 warnings across all 7 crates), `cargo test` (`18/18` in `rust/app` + `2/2` in each of the 6 library crates), `rust-anything app replay . --build "rust/app/target/release/server.exe"` (**`97/97 cases passed`**, `0.0%` fallback), and full live smoke check against updated `.env` (Aiven Postgres `db.ok: true` with 1988 markets / 37 wallets / 24 signals / 5000 trades hydrated; Aiven Valkey `PONG` `98ms` latency; Aiven OpenSearch `status: green` + `/api/search`; Alchemy Arc Testnet RPC `blockNumber` & `treasuryUsdc`; live `/api/agents/{roster,feed,reputation,pnl,duels,bonds/report}`, `/api/stats`, `/api/leaderboard`, `/api/live`, `/api/blog`, `/api/alpha/list`, `/api/x402/{payments,signals}`, `/api/streams/{live,history,stats/summary}`, plus `ops topup-agents --once --dry-run` & `ops cleanup-markets` dry-run with `0` SQL errors; `.env` remains git-ignored)

## Out of Scope / Trimmed (ADR-002)
- `better-sqlite3` (unused)
- `mem0ai` / `composio-core` / `@composio/core` (deprecated/replaced)
