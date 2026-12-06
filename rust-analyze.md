# Rust migration plan: puls_backend (TypeScript/JavaScript)

1 package, 72 source files (21351 lines), 26 test files, 0 UI files, grouped into 3 units.

| Ready | Caution | Blocked | Keep in source language |
| ---: | ---: | ---: | ---: |
| 0 | 3 | 0 | 0 |

## Start here

Best first ports: safe to port (readiness) and worth porting (loops and string work, tests, size).

| # | Unit | Lines | Priority | Readiness | Tests | Bridge | Main risks |
| ---: | --- | ---: | ---: | ---: | ---: | --- | --- |
| 1 | `lib/` | 12097 | 22 | 0 | 24 | napi-rs | String offsets and slicing (191); Regex features the `regex` crate lacks (56); Date parsing (38) |

### `lib/`

12097 lines in 49 files, wave 0, priority 22, readiness 0, bridge **napi-rs**.

- 9 npm dependencies not in the crate table: check them by hand.
- verifyPulsDirectToken: `token` is decoded inside (Buffer.from(parts[2], 'base64url'), lib/auth_verify.js:61): generated strings may miss cases that depend on the decoded content. Record real payloads with `--inputs`.
- verifySupabaseJwt: `token` is decoded inside (Buffer.from(parts[2], 'base64url'), lib/auth_verify.js:125): generated strings may miss cases that depend on the decoded content. Record real payloads with `--inputs`.
- cacheGet: `key` is decoded inside (JSON.parse(raw), lib/redis.js:81): generated strings may miss cases that depend on the decoded content. Record real payloads with `--inputs`.
- Leaf: imports no other unit.
- 24 test files import it directly.
- Status caution: listed under start here only because fewer than three units are ready. Read its risks before you pick it.
- String offsets and slicing x191: `lib/agent_duel.js:165`, `lib/agent_duel.js:397`, `lib/agent_duel.js:416`
- Regex features the `regex` crate lacks x56: `lib/agent_chat_helpers.js:30`, `lib/agent_chat_helpers.js:42`, `lib/agent_chat_helpers.js:43`
- Date parsing x38: `lib/agent_bond.js:263`, `lib/agent_bond.js:387`, `lib/agent_duel.js:569`
- Async and promises x1069: `lib/agent_bond.js:78`, `lib/agent_bond.js:82`, `lib/agent_bond.js:109`
- State outside the arguments (globals, environment) x196: `lib/agent_bond.js:29`, `lib/agent_bond.js:30`, `lib/agent_bond.js:31`
- Insertion-ordered maps and object keys x137: `lib/agent_bond.js:185`, `lib/agent_bond.js:274`, `lib/agent_bond.js:344`
- Dynamic typing x27: `lib/agent_chat_helpers.js:33`, `lib/agent_memory.js:156`, `lib/agent_memory.js:173`
- URL and encoding APIs x14: `lib/agent_research.js:81`, `lib/agent_research.js:143`, `lib/agent_research.js:184`
- Reflection and prototypes x2: `lib/creator_signals.js:119`, `lib/observability.js:76`
- Class inheritance x1: `lib/events.js:65`
- Exceptions x453: `lib/agent_bond.js:79`, `lib/agent_bond.js:108`, `lib/agent_bond.js:147`
- Number semantics x270: `lib/agent_bond.js:33`, `lib/agent_bond.js:34`, `lib/agent_bond.js:188`
- Clock and random numbers x177: `lib/agent_bond.js:263`, `lib/agent_bond.js:324`, `lib/agent_bond.js:387`
- JSON round-trips x60: `lib/agent_oracle.js:55`, `lib/agent_reputation.js:117`, `lib/agent_reputation.js:210`

## Order by package

Packages come after the workspace packages they use. Inside a package, port by wave: a unit's imports are in earlier waves.

### 1. backend (`.`, node, 26 test files)

| Wave | Unit | Status | Lines | Readiness | Bridge | Main risks |
| ---: | --- | --- | ---: | ---: | --- | --- |
| 0 | `lib/` | caution | 12097 | 0 | napi-rs | String offsets and slicing (191); Regex features the `regex` crate lacks (56) |
| 1 | `scripts/` | caution | 1041 | 0 | napi-rs | String offsets and slicing (16); Regex features the `regex` crate lacks (2) |
| 1 | `server.js` | caution | 8213 | 0 | napi-rs | String offsets and slicing (100); Regex features the `regex` crate lacks (23) |

## npm dependencies

| Package | Units | Rust | Fit | Note |
| --- | ---: | --- | --- | --- |
| `@supabase/supabase-js` | 3 | ? | unknown |  |
| `viem` | 3 | ? | unknown |  |
| `@circle-fin/developer-controlled-wallets` | 2 | ? | unknown |  |
| `@circle-fin/x402-batching` | 2 | ? | unknown |  |
| `@composio/core` | 2 | ? | unknown |  |
| `@circle-fin/adapter-circle-wallets` | 1 | ? | unknown |  |
| `@circle-fin/app-kit` | 1 | ? | unknown |  |
| `@opensearch-project/opensearch` | 1 | ? | unknown |  |
| `@sentry/node` | 1 | ? | unknown |  |
| `composio-core` | 1 | ? | unknown |  |
| `express-rate-limit` | 1 | ? | unknown |  |
| `mem0ai` | 1 | ? | unknown |  |
| `express` | 1 | axum | partial | Middleware ports by hand. |
| `pino` | 1 | tracing | partial | Output format and the DEBUG namespace variable differ from tracing's. |
| `socket.io` | 1 | socketioxide | partial |  |
| `dotenv` | 2 | dotenvy | good |  |
| `pg` | 2 | tokio-postgres, sqlx | good |  |
| `compression` | 1 | tower-http | good | middleware moves into the axum layer stack |
| `cors` | 1 | tower-http | good | middleware moves into the axum layer stack |
| `ioredis` | 1 | redis | good |  |
| `node-fetch` | 1 | reqwest | good |  |
| `ws` | 1 | tokio-tungstenite | good |  |

## Risk guide

- **String offsets and slicing** (High): Rust slices strings at UTF-8 byte offsets that fall on character boundaries. Convert offsets from the source's indexing units as needed and test with non-ASCII text.
- **Regex features the `regex` crate lacks** (High): Lookaround, backreferences and the `y` flag are not in the `regex` crate. Use `fancy-regex` for those patterns, or rewrite them, and test them on non-ASCII text: `\w`, `\b` and case-insensitive matching differ between engines even where a pattern compiles. JS `/i` without `u` never matches a non-ASCII letter to an ASCII one, Rust `(?i)` does (`ſ` matches `s`, the Kelvin sign `K` matches `k`): write `(?i-u)` or compare with `eq_ignore_ascii_case`.
- **Dynamic typing** (Medium): Values whose shape is checked at runtime need an explicit Rust enum or `serde_json::Value`.
- **Insertion-ordered maps and object keys** (Medium): JS Map, Set and object keys keep insertion order. `HashMap` does not: use `indexmap` wherever order reaches output. With serde_json's `preserve_order`, `Map::remove` swaps the last key into the hole: use `shift_remove` for JS `delete`. Sort with `js::sort` when a comparator can return NaN: the order then depends on V8's algorithm.
- **Exceptions** (Low): Represent source exceptions with `Result`. Preserve the original exception type and message when errors cross the bridge.
- **Async and promises** (Medium): Promises become futures. Bridge with napi-rs `async fn` or `wasm-bindgen-futures`, or keep the async shell in JS and port the sync core.
- **Class inheritance** (Medium): Class hierarchies become traits plus composition; `instanceof` checks become enums.
- **Reflection and prototypes** (Medium): Proxy, Reflect, Symbol and prototype tricks need a redesign, not a translation.
- **Number semantics** (Low): JS numbers are f64; bitwise ops truncate to i32; parseInt is lenient. Pick Rust integer types deliberately. Printing differs: `${n}` gives `1e+21`, `1e-7` and `0` for -0 where Rust's `{}` does not, so use `js::number_to_string`. `Math.round` rounds halves up (-2.5 gives -2), Rust's `round` away from zero: use `js::math_round`. `toFixed` rounds exact halves up ((2.5).toFixed(0) is "3"), Rust's `{:.0}` to even.
- **JSON round-trips** (Low): JSON.stringify key order and number formatting must match `serde_json` output if the result is user-visible.
- **Clock and random numbers** (Low): Results that depend on the time or on random numbers differ on every run, so a plain recording cannot pin them down. Record with `record --pin-clock` (TS/JS with the napi bridge, Python): `Date.now()`, `new Date()` and `Math.random` (`time.time`, `datetime.now` and `random`) then return fixed values during record, diff and gate, and the port reads the same ones from `src/port/pinned.rs` (`now_ms()`, `random()`, a documented mulberry32). Or pass the time and the seed in as parameters.
- **Intl and locale-aware strings** (High): `Intl.Segmenter`, `Intl.Collator`, `normalize` and the `toLocale*` methods run on the engine's ICU data. ICU4X (`icu_segmenter`, `icu_collator`, `icu_normalizer`) covers them, but engines still differ at the edges: V8 splits a katakana compound such as "ドラゴンクエスト" with its CJK dictionary where ICU4X keeps it whole. Record CJK, Thai and accented inputs, and list a difference you accept in `known-diffs.jsonl`.
- **Date parsing** (High): `Date.parse` and `new Date(string)` accept implementation-defined formats: V8 takes `Wed, 25 Nov 2026 10:00:00 GMT`, `May 1, 21` and `Wed Sep 1 2021 08:43:51 (Coordinated Universal Time)`, rolls `2026-02-30` over to 2 March, and reads a date-time without a zone in local time. No crate parses the same set. Port the formats the data really holds, and test them with a generator of date strings, not only the recorded cases: dates inside other encodings rarely come out of `record` or `fuzz`.
- **URL and encoding APIs** (Medium): `new URL` and `URLSearchParams` follow the WHATWG URL standard: the `url` crate does too (`host` with a default port dropped, IDNA to Punycode, `query_pairs` for `searchParams`). `atob` validates its input before decoding, `TextDecoder` replaces bad UTF-8 and drops a leading BOM, `btoa` takes Latin-1: port each exactly, and record malformed inputs.
- **State outside the arguments (globals, environment)** (Medium): A function that reads or changes a module, package or global variable, or reads the environment, does not depend on its arguments alone: a port owns a second copy of the variable (other code of the source module no longer sees its changes) and a recording holds this machine's value. `bridge` keeps such an export in the source language; port it together with the state, or pass the state in as a parameter.

## Whole app

Shape: **server**.

| Entry point | Kind | Found from |
| --- | --- | --- |
| `lib/observability.js` | server | `express()` at lib/observability.js:12 |
| `scripts/cleanup_stale_markets.mjs` | cli | `#!/usr/bin/env node` at scripts/cleanup_stale_markets.mjs:1 |
| `scripts/topup_agents.mjs` | cli | `#!/usr/bin/env node` at scripts/topup_agents.mjs:1 |
| `server.js` | server | `express()` at server.js:7 |

### Every dependency

| Dependency | Declared | Used by | Rust | Fit | Note |
| --- | --- | --- | --- | --- | --- |
| `@supabase/supabase-js` | yes | 3 | ? | unknown |  |
| `viem` | yes | 3 | ? | unknown |  |
| `@circle-fin/developer-controlled-wallets` | yes | 2 | ? | unknown |  |
| `@circle-fin/x402-batching` | yes | 2 | ? | unknown |  |
| `@composio/core` | yes | 2 | ? | unknown |  |
| `@circle-fin/adapter-circle-wallets` | yes | 1 | ? | unknown |  |
| `@circle-fin/app-kit` | yes | 1 | ? | unknown |  |
| `@opensearch-project/opensearch` | yes | 1 | ? | unknown |  |
| `@sentry/node` | yes | 1 | ? | unknown |  |
| `composio-core` | yes | 1 | ? | unknown |  |
| `express-rate-limit` | yes | 1 | ? | unknown |  |
| `mem0ai` | yes | 1 | ? | unknown |  |
| `@circle-fin/cli` | yes | 0 | ? | unknown |  |
| `@circle-fin/user-controlled-wallets` | yes | 0 | ? | unknown |  |
| `@google/genai` | yes | 0 | ? | unknown |  |
| `@x402/core` | yes | 0 | ? | unknown |  |
| `@x402/evm` | yes | 0 | ? | unknown |  |
| `express` | yes | 1 | axum | partial | Middleware ports by hand. |
| `pino` | yes | 1 | tracing | partial | Output format and the DEBUG namespace variable differ from tracing's. |
| `socket.io` | yes | 1 | socketioxide | partial |  |
| `zod` | yes | 0 | serde, garde | partial | Schemas become types plus validation; error messages will differ. |
| `dotenv` | yes | 2 | dotenvy | good |  |
| `pg` | yes | 2 | tokio-postgres, sqlx | good |  |
| `compression` (also `cors`) | yes | 1 | tower-http | good | middleware moves into the axum layer stack |
| `ioredis` | yes | 1 | redis | good |  |
| `undici` (also `node-fetch`) | yes | 1 | reqwest | good |  |
| `ws` | yes | 1 | tokio-tungstenite | good |  |
| `better-sqlite3` | yes | 0 | rusqlite | good |  |
| `uuid` | yes | 0 | uuid, nanoid | good |  |

### Pieces, in port order

- wave 0: `lib/` (12097 lines)
- wave 1: `scripts/` (1041 lines)
- wave 1: `server.js` (8213 lines)

### Decisions for the user

**D1** (shape): The app is a server, entered through lib/observability.js, scripts/cleanup_stale_markets.mjs, scripts/topup_agents.mjs, server.js. Port every entry point, in that shape?

> Yes: an axum front door (`app front-door`) takes the server over first

**D2** (dependency @supabase/supabase-js): Which crate replaces @supabase/supabase-js (used by 3 units)?

> Research it against primary sources into rust/research/@supabase-supabase-js.md before porting what uses it

**D3** (dependency viem): Which crate replaces viem (used by 3 units)?

> Research it against primary sources into rust/research/viem.md before porting what uses it

**D4** (dependency @circle-fin/developer-controlled-wallets): Which crate replaces @circle-fin/developer-controlled-wallets (used by 2 units)?

> Research it against primary sources into rust/research/@circle-fin-developer-controlled-wallets.md before porting what uses it

**D5** (dependency @circle-fin/x402-batching): Which crate replaces @circle-fin/x402-batching (used by 2 units)?

> Research it against primary sources into rust/research/@circle-fin-x402-batching.md before porting what uses it

**D6** (dependency @composio/core): Which crate replaces @composio/core (used by 2 units)?

> Research it against primary sources into rust/research/@composio-core.md before porting what uses it

**D7** (dependency @circle-fin/adapter-circle-wallets): Which crate replaces @circle-fin/adapter-circle-wallets (used by 1 unit)?

> Research it against primary sources into rust/research/@circle-fin-adapter-circle-wallets.md before porting what uses it

**D8** (dependency @circle-fin/app-kit): Which crate replaces @circle-fin/app-kit (used by 1 unit)?

> Research it against primary sources into rust/research/@circle-fin-app-kit.md before porting what uses it

**D9** (dependency @opensearch-project/opensearch): Which crate replaces @opensearch-project/opensearch (used by 1 unit)?

> Research it against primary sources into rust/research/@opensearch-project-opensearch.md before porting what uses it

**D10** (dependency @sentry/node): Which crate replaces @sentry/node (used by 1 unit)?

> Research it against primary sources into rust/research/@sentry-node.md before porting what uses it

**D11** (dependency composio-core): Which crate replaces composio-core (used by 1 unit)?

> Research it against primary sources into rust/research/composio-core.md before porting what uses it

**D12** (dependency express-rate-limit): Which crate replaces express-rate-limit (used by 1 unit)?

> Research it against primary sources into rust/research/express-rate-limit.md before porting what uses it

**D13** (dependency mem0ai): Which crate replaces mem0ai (used by 1 unit)?

> Research it against primary sources into rust/research/mem0ai.md before porting what uses it

**D14** (dependency @circle-fin/cli): Which crate replaces @circle-fin/cli (declared, no unit imports it)?

> Research it against primary sources into rust/research/@circle-fin-cli.md before porting what uses it

**D15** (dependency @circle-fin/user-controlled-wallets): Which crate replaces @circle-fin/user-controlled-wallets (declared, no unit imports it)?

> Research it against primary sources into rust/research/@circle-fin-user-controlled-wallets.md before porting what uses it

**D16** (dependency @google/genai): Which crate replaces @google/genai (declared, no unit imports it)?

> Research it against primary sources into rust/research/@google-genai.md before porting what uses it

**D17** (dependency @x402/core): Which crate replaces @x402/core (declared, no unit imports it)?

> Research it against primary sources into rust/research/@x402-core.md before porting what uses it

**D18** (dependency @x402/evm): Which crate replaces @x402/evm (declared, no unit imports it)?

> Research it against primary sources into rust/research/@x402-evm.md before porting what uses it

**D19** (dependency express): express maps to axum only in part (used by 1 unit; Middleware ports by hand). Use it?

> Use axum, and record cases for the behavior it does not cover

**D20** (dependency pino): pino maps to tracing only in part (used by 1 unit; Output format and the DEBUG namespace variable differ from tracing's). Use it?

> Use tracing, and record cases for the behavior it does not cover

**D21** (dependency socket.io): socket.io maps to socketioxide only in part (used by 1 unit). Use it?

> Use socketioxide, and record cases for the behavior it does not cover

**D22** (dependency zod): zod maps to serde, garde only in part (declared, no unit imports it; Schemas become types plus validation; error messages will differ). Use it?

> Use serde, garde, and record cases for the behavior it does not cover

