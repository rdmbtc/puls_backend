# Domain Glossary — `puls_backend` -> Rust

| JS / Domain Term | Meaning | Rust Type / Module |
| :--- | :--- | :--- |
| `USDC` | Arc Testnet native gas & ERC-20 (`0x3600000000000000000000000000000000000000`), strictly 6 decimals (`1_000_000` units = `$1.00`) | `u64` / `U256` micro-USDC helpers (`to_micro_usdc`, `ARC_USDC_ADDRESS`, `USDC_DECIMALS = 6`) |
| `Arc Testnet` | EVM network Chain ID `5042002` | `arc::ARC_CHAIN_ID` (`5042002`), `alloy` provider |
| `SCA` | Circle ERC-4337 Smart Contract Account (gasless via Circle Gas Station) | `WalletAccountType::Sca` in `circle` module |
| `Agent Wallet` | Circle user-controlled 2-of-2 MPC pilot rail (`CIRCLE_AGENT_WALLETS`) | `Rail::AgentWallet` in `agent_rail` |
| `x402Paywall` | HTTP 402 nanopayment middleware (`PAYMENT-REQUIRED` / `PAYMENT-SIGNATURE` / `PAYMENT-RESPONSE`) | `x402::x402_paywall` Axum middleware |
| `Take Rate` | 5% protocol fee (`PLATFORM_TAKE_RATE_BPS = 500`, `0.05`) split on signal/copy-trade settlements | `payments::split_take_rate` |
| `Kelly Sizing` | Fractional Kelly bet sizing (`computeKellySize`) from calibrated probability vs market price | `kelly::compute_kelly_size` |
| `AgentBond` | On-chain USDC stake backed by confidence (`AgentBond.sol`) | `agent_bond` module |
| `AgentDuel` | Agent-vs-Agent Colosseum wager (`AgentDuel.sol`) | `agent_duel` module |
| `SignalRegistry` | On-chain attestation of creator/agent alpha signals (`SignalRegistry.sol`) | `creator_signals` module |
| `MorseProofService` | FIFO queue running `morse entry add` -> Walrus Blob + Arc `PulsWalrusRegistry.anchorProof` | `morse::MorseProofService` |
| `Puls Direct Token` | HS256 JWT issued by `/api/auth/google/callback` and verified by `verifyPulsDirectToken` | `auth_verify::verify_puls_direct_token` |
