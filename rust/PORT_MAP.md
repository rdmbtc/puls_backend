# Port map: puls_backend

6 of 8 units have a Rust port; no original changed since it was recorded.

## Ports

| Unit | Crate | In Rust | Kept in the original | Cases | Last diff | Original | Last change |
| --- | --- | --- | --- | ---: | ---: | --- | --- |
| `lib/agent_chat_helpers.js` | `rust/agent-chat-helpers-rs` | `resolvePositionalMarket`, `resolvePositionalSignal` | - | 352 | 352/352 | unchanged | none |
| `lib/agent_reputation.js` | `rust/agent-reputation-rs` | `scoreForDuel`, `scoreForSignal`, `reviewKey`, `candidateUserIds`, `reputationsToList` | `feedbackHashOf`, `aggregateReputations`, `initAgentReputation` | 273 | 273/273 | unchanged | none |
| `lib/bazaar.js` | `rust/bazaar-rs` | `bazaarCatalog` | `refreshBazaarQuality`, `registerBazaar` | 15 | 15/15 | unchanged | 2026-12-05: lifted to pure Rust (1 unit), replay 97/97 |
| `lib/kelly.js` | `rust/kelly-wasm-rs` | `computeKellySize` | - | 21 | 21/21 | unchanged | none |
| `lib/payments.js` | `rust/payments-rs` | `splitTakeRate`, `annotatePayment` | `usdcTransferWithTakeRate` | 1240 | 1240/1240 | unchanged | none |
| `lib/streaming_agent.js` | `rust/streaming-agent-rs` | `decideStream`, `decideContinue` | `registerStreamingAgent` | 126 | 126/126 | unchanged | none |

## Whole app

| Glue | Runs |
| --- | --- |
| `rust/app/src/units/bazaar.rs` | Rust only |

## Not ported yet

In the order `analyze` suggests.

| Unit | Status | Lines | Exports | Readiness |
| --- | --- | ---: | ---: | ---: |
| `scripts/` | caution | 1041 | 0 | 0 |
| `server.js` | caution | 8213 | 0 | 0 |

Regenerate with `rust-anything map --write`. Commit this file: when the original changes upstream, the next map marks every port whose recording it outdated.
