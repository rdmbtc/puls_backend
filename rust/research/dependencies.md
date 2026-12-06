# Dependency Research (`puls_backend` -> Rust Crates)

Every non-trivial npm dependency identified by `rust-anything analyze --whole-app` mapped to primary Rust crates:

| npm Package | Rust Replacement | Rationale & Notes |
| :--- | :--- | :--- |
| `express` (`5.x`) + `cors` + `compression` | `axum 0.8` + `tower-http` (`cors`, `compression-gzip`) | Exact HTTP routing, headers (`Cache-Control`, exposed `PAYMENT-REQUIRED`), raw body capture for Circle ECDSA webhooks. |
| `express-rate-limit` | Custom sliding-window / `redis` Lua or `governor` | Must preserve `CF-Connecting-IP` / `req.ip` key generation and standard `RateLimit-*` / `Retry-After` headers. |
| `socket.io` | `socketioxide` | Protocol-compatible Socket.IO v4 server (`socket_io_client ^3.0.0` in Flutter). |
| `ws` | `tokio-tungstenite` (or `axum::extract::ws`) | Raw WebSocket stream endpoint compatibility. |
| `pg` + `@supabase/supabase-js` | `sqlx` (`postgres`, `runtime-tokio`, `rustls`) + `reqwest` (Auth/JWKS) | Direct `DATABASE_URL` PostgreSQL pool; replaces `neon_supabase_adapter.js` query builder. |
| `ioredis` | `redis` (`tokio-comp`, `rustls`) | Valkey/Redis cache & rate-limit counters with in-memory fallback when `VALKEY_URL` is unset. |
| `viem` | `alloy 1.0` (`full`) | Arc Testnet (`5042002`), USDC `0x3600...0000` (6 decimals), `sol!` contract ABIs, EIP-712 typed data, Multicall3 batching. |
| `@circle-fin/developer-controlled-wallets` | `reqwest` + `rsa` (`Oaep<Sha256>`) + `base64` | Encrypt 32-byte hex entity secret with Circle public key (RSA-OAEP SHA-256) and call Circle W3S REST API (`/v1/w3s/...`). |
| `@circle-fin/x402-batching` / `@x402/*` | `axum` middleware + `alloy` EIP-712 + `reqwest` | Advertise `PAYMENT-REQUIRED` (`maxTimeoutSeconds = 691200`), verify & settle `PAYMENT-SIGNATURE` via `https://gateway-api-testnet.circle.com`. |
| `@opensearch-project/opensearch` | `reqwest` | Lightweight OpenSearch `_search` / `_doc` HTTP JSON calls with optional TLS CA pinning. |
| `@sentry/node` + `pino` | `sentry` + `tracing` / `tracing-subscriber` | Structured JSON logs + request-id correlation + optional Sentry DSN capture. |
| `@google/genai` / LLM pool | `reqwest` | Unified async client for OpenAI-compatible (`/chat/completions`) and Gemini REST endpoints with 429 cooldown rotation. |
| `zod` | `serde` + `serde_json` + custom validation | Typed request deserialization returning matching HTTP 400 JSON `{ error }`. |
| `mem0ai`, `@composio/core`, `composio-core`, `better-sqlite3` | Trimmed / dropped (ADR-002) | `better-sqlite3` unused; `composio-core` deprecated; memory/social handled cleanly without heavy Node wrappers. |
