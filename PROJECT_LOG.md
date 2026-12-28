# Project Execution Log (`cryp`)

> Mandatory audit log of every step performed, file created, tool check, understanding, and verification result.

---

## 2026-12-13

### Step 1: Workspace & Toolchain Inspection
- **Workspace:** `c:\Users\Krrish Rebba\OneDrive\ドキュメント\cryp`
- **Initial Git Status:** `NO_GIT_REPO` (directory contained only `m.pdf`).
- **Source Specification:** Read `m.pdf` ("Flash Loan Economics", 6 pages).
  - Architecture to implement (Section 3, using **Rust + Solidity**):
    1. **Foundry (`anvil`)** local L2 fork testing (Arbitrum / Base).
    2. **Solidity Smart Contract (`FlashLoanArbitrage.sol`)**: Generalized Aave V3 `FlashLoanSimpleReceiverBase` contract accepting dynamic parameters (`routerA`, `routerB`, `tokenOut`, `minProfit`) via calldata, with a **50% / 50% treasury split** in `executeOperation` (50% net profit routed to a savings wallet, 50% retained in operating wallet/contract).
    3. **Rust Off-Chain Bot**: Deterministic scanner & simulator connecting to RPC/WebSocket, monitoring two Uniswap V2-compatible routers, simulating swaps via `eth_call`/`estimateGas`, and submitting `executeArbitrage` only when `Gross Gain - Flash Loan Fee - Gas Cost - 31.2% Tax > Target Profit` (India Income-tax Act 2025 VDA rules: 30% + 4% cess = 31.2% on gross gain with zero expense deductions).
    4. **Automated Tax & Profit Logging**: Recording transaction hash, timestamp, token amounts, INR conversion rate, and 1% TDS / 31.2% tax metrics to local SQLite/CSV for Schedule VDA filing.
- **Toolchain Check Results:**
  - `rustc`: `NOT_FOUND`
  - `cargo`: `NOT_FOUND`
  - `forge`: `NOT_FOUND`
  - `anvil`: `NOT_FOUND`
  - `cast`: `NOT_FOUND`
  - `node`: `C:\Program Files\nodejs\node.exe` (`v24.11.1`)
  - `npm`: `C:\Program Files\nodejs\npm.ps1` (`11.5.2`)
  - `git`: `2.49.0.windows.1`
  - `gh`: `2.102.1` (authenticated as `Krrish-Rebba`)

### Step 2: Version Control Setup
- Created `.gitignore` to exclude `.env`, `target/`, `out/`, `cache/`, `broadcast/`, `node_modules/`, `contracts/lib/`, and local `.db`/`.csv` tax logs.
- Created `PROJECT_LOG.md`.
- Initialized local Git repository (`main`) and created private GitHub repository `https://github.com/Krrish-Rebba/cryp`.

### Step 3: Toolchain Installation & Observed Environment Findings
- **Foundry (`v1.10.1`):** Installed `forge`, `anvil`, `cast` to `C:\Users\Krrish Rebba\.foundry\bin`.
- **Solidity Compiler (`solc 0.8.20`):** `forge` failed to auto-download `solc` due to `invalid peer certificate: UnknownIssuer` (`rustls`/proxy TLS). Downloaded `solc-windows-amd64-v0.8.20+commit.a1b79de6.exe` directly via PowerShell to `C:\Users\Krrish Rebba\.svm\0.8.20\solc-0.8.20.exe`.
- **Foundry Path Issue on Windows:** `forge build`/`forge test` passes `--base-path` containing the non-ASCII folder `ドキュメント`, which `solc-0.8.20.exe` mangles to `??????` (`Base path does not exist: "/Users/Krrish Rebba/OneDrive/??????/cryp/contracts"`, exit code `1`, `os error 232`).
  - Verified `FlashLoanArbitrage.sol` compiles cleanly (`EXIT:0`) when invoked directly with `solc-0.8.20.exe` using the Windows 8.3 short path (`c:\Users\KRRISH~1\OneDrive\9831~1\cryp\CONTRA~1`).
- **Rust (`1.100.1`):** `rustup` failed with `UnknownIssuer` / `SEC_E_UNTRUSTED_ROOT (0x80090325)`. Installed `Rustlang.Rust.MSVC` (`1.100.1`) via `winget` (`rustc 1.100.1`, `cargo 1.100.1`, completed cleanly).
- **Verified Rust `tax.rs` Unit Tests:** Ran `rustc --test bot\src\tax.rs` -> `3 passed; 0 failed` (`test_scenario_b_small_l2_loan_profitable`, `test_scenario_c_medium_l2_loan_profitable`, `test_scenario_d_high_gas_mev_fails_post_tax`).
- **Cargo Network Blocker:** `cargo test` failed to fetch `crates.io` index (`[60] SSL peer certificate or SSH remote key was not OK (schannel: SEC_E_UNTRUSTED_ROOT (0x80090325))` via local HTTP CONNECT proxy).

### Step 4: Files Created
- `.env.example` — Environment configuration template for L2 RPC, contract/router/token addresses, loan/profit thresholds, and Indian VDA tax settings.
- `contracts/foundry.toml` — Foundry config targeting `solc 0.8.20` with `@aave/core-v3` and `@openzeppelin/contracts` remappings.
- `contracts/package.json` — Installed `@aave/core-v3` and `@openzeppelin/contracts`.
- `contracts/src/FlashLoanArbitrage.sol` — Generalized Aave V3 `FlashLoanSimpleReceiverBase` contract with `executeArbitrage`, `executeOperation` (atomic 50/50 treasury split to `savingsWallet`), `setSavingsWallet`, and `withdraw`.
- `contracts/test/FlashLoanArbitrage.t.sol` — Foundry tests for 50/50 profit split, unprofitable trade revert, `onlyOwner`/`POOL` access control, and `withdraw`/`setSavingsWallet`.
- `bot/Cargo.toml` — Rust crate manifest (`alloy`, `tokio`, `rusqlite`, `csv`, `dotenvy`, `chrono`, `tracing`, `anyhow`, `serde`).
- `bot/src/config.rs` — `.env` loader (`BotConfig`).
- `bot/src/tax.rs` — Indian VDA tax calculator (31.2% tax on gross swap gain with zero deductions, 1% TDS) with unit tests for Scenarios B, C, and D from `m.pdf`.
- `bot/src/logger.rs` — SQLite (`vda_trades` table) + CSV (`trades_vda.csv`) logger (`TaxLogger`).
- `bot/src/scanner.rs` — Arbitrage scanner (`IUniswapV2Router::getAmountsOut`), `eth_estimateGas` simulation, post-tax profitability gate, and `executeArbitrage` submission.
- `bot/src/main.rs` — Tokio polling loop with `is_executing` reentrancy guard.
- `README.md` — Project overview and setup instructions.

### Step 5: Free Bot Upgrades & Paper-Testing Check
- Upgraded `bot/src/config.rs`, `bot/src/scanner.rs`, `bot/src/main.rs`, and `.env.example`:
  - Added optional `WS_URL` WebSocket mode subscribing to Uniswap V2 `Sync` events (`eth_subscribe`) with HTTP polling fallback.
  - Added bidirectional (`A->B` and `B->A`) and multi-pair (`TARGET_TOKENS` comma-separated) scanning.
  - Added paper-trade (`DRY_RUN=true`) SQLite/CSV logging (`PAPER_<dir>_<ts>`).
- Checked `cast block-number --rpc-url https://mainnet.base.org`: failed with `invalid peer certificate: UnknownIssuer` due to local proxy `127.0.0.1:62346` (`HTTP_PROXY` / `HTTPS_PROXY`), blocking both `cargo` crate downloads and `anvil` live L2 forking until the proxy's root CA is trusted in Windows.

### Step 6: Cargo Build & Test Verification
- User verified `cast block-number --rpc-url https://mainnet.base.org` (`69857248`) and downloaded all 399 `crates.io` dependencies (`alloy v0.8.3`, `rusqlite v0.32.1`, etc.) after clearing `HTTP_PROXY`/`HTTPS_PROXY`.
- Fixed `Provider<T>` transport generic bound (`T: Transport + Clone, P: Provider<T>`) in `bot/src/scanner.rs` for `alloy 0.8.3`.
- Ran `cargo test --offline` in `bot/`: compiled cleanly in 13.56s (`3 passed; 0 failed`).

### Step 7: Local Base Mainnet Anvil Fork Deployment & Paper-Test Configuration
- Verified Anvil Base Mainnet fork (`chainId = 0x2105` / `8453`) running on `http://127.0.0.1:8545`.
- Verified Base Mainnet addresses on fork via `cast`:
  - `Aave V3 PoolAddressesProvider`: `0xe20fCBdBfFC4Dd138cE8b2E6FBb6CB49777ad64D` -> `Pool`: `0xA238Dd80C259a72e81d7e4664a9801593F98d1c5`
  - `Uniswap V2 Router02`: `0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24`
  - `BaseSwap Router02`: `0x327Df1E6de05895d2ab08513aaDD9313Fe505d86`
  - `WETH`: `0x4200000000000000000000000000000000000006`
  - `USDC`: `0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913`
- Enabled `optimizer = true` and `via_ir = true` in `contracts/foundry.toml` (resolving `Stack too deep` in `executeOperation`).
- Deployed `FlashLoanArbitrage` (`BYTECODE_LEN: 8360`) to local Anvil fork at `0xdd052acfcdd62f9b2b8ccff19badda8219c6d084` (`tx: 0x95c888da0091af67ce47d7101fb4aee128ffbc55494fb924e05fea8911683735`).
- Configured gitignored `.env` for `DRY_RUN=true` paper trading.

### Step 8: Paper-Test Runner Script
- Added `scripts/run_paper_test.ps1` to automate compiling `FlashLoanArbitrage.sol`, deploying to `http://127.0.0.1:8545`, updating `CONTRACT_ADDRESS` in `.env`, and launching `bot/target/release/cryp-arb-bot.exe`.

### Step 9: Live Base Mainnet WebSocket Paper-Trading Upgrade
- Updated `bot/src/scanner.rs`:
  - Switched WebSocket mode to `provider.subscribe_blocks()` (`newHeads`) to scan every new Base block without triggering public RPC log-filter rate limits.
  - Added `PAPER_FALLBACK_GAS_UNITS = 350_000` in `DRY_RUN=true` mode when `estimate_gas` is unavailable on live RPCs (never used when `DRY_RUN=false`).
- Verified `cargo test --offline` (3 passed, 0 failed) and `cargo build --release --offline` (17.79s).
- Updated gitignored `.env` to `RPC_URL=https://mainnet.base.org`, `WS_URL=wss://base-rpc.publicnode.com`, `DRY_RUN=true`.

### Step 10: Hydrogen Spec Multi-Worker Workspace & Balancer V2 Executor
- Implemented `contracts/src/FlashArbExecutor.sol` (zero-fee Balancer V2 `IFlashLoanRecipient` with `minOnChainProfit` guard and 50/50 treasury split) and `contracts/test/FlashArbExecutor.t.sol`; compiled `FlashArbExecutor.sol` cleanly with `solc 0.8.20` (`SOLC_EXIT:0`).
- Converted repository to a Cargo workspace (`Cargo.toml`) with 5 modular crates matching `flash_loan_arbitrage_hydrogen_spec.json`:
  - `crates/shared`: `SystemConfig`, exact Indian VDA tax equations (`0.312 * max(0, gross_gain_inr)`, break-even & `>= INR 85` target formulas, 1% TDS tracking), `VirtualLedger` (SQLite + CSV).
  - `crates/discovery`: `bot_1_discovery` factory `getPair` + `getReserves` dead-pool filter.
  - `crates/monitor`: `bot_2_monitor` WebSocket (`subscribe_blocks`) / HTTP multi-size bidirectional scanner emitting `ArbitrageSignal` over `mpsc`.
  - `crates/simulator`: `bot_3_simulator` `eth_estimateGas` (with `DRY_RUN` `350,000` gas fallback) + `>= INR 85` post-tax filter emitting `SimulatedTrade`.
  - `crates/executor`: `bot_4_executor` with `max_daily_reverts = 3` circuit breaker, `MAX_GAS_GWEI` cap, shadow/paper ledger logging, and `INR 1,500` Phase-4 milestone tracking.
  - `bot/src/main.rs`: Orchestrates all 4 async workers via `tokio::sync::mpsc` channels.
- Verified `cargo check --workspace --offline`, `cargo test --workspace --offline`, and `cargo build --release --workspace --offline` (exit code `0`, `2m 11s`).

### Step 11: Monitor WebSocket Reconnect & HTTP Fallback Fix
- Fixed `crates/monitor/src/lib.rs`: `run_ws_monitor` returning `Ok(())` when `wss://base-rpc.publicnode.com` closed the pubsub channel previously broke out of the monitor loop and exited the bot.
- Updated `run_monitor` to reconnect on stream close, fall back automatically to HTTP polling (`https://mainnet.base.org`) after 3 consecutive short (<15s) disconnects, and log `Monitor scanning live block` periodically.
- Rebuilt `cargo build --release --workspace --offline` (`49.74s`, exit code `0`).

### Step 12: Long-Tail Pair Discovery & HTTP Heartbeat
- Upgraded `crates/discovery/src/lib.rs` to scan the latest 80 pairs on `FACTORY_B` (BaseSwap), cross-check `FACTORY_A` (Uniswap V2), and filter for shared WETH pairs with `>= 0.05 WETH` liquidity (up to 15 pairs).
- Upgraded `crates/monitor/src/lib.rs` to log `Monitor HTTP heartbeat` on poll #1 and every 10 polls with `block`, `pairs`, and `best_spread_bps`.
- Verified `cargo test --workspace --offline` (`shared`: 2 passed, 0 failed) and `cargo build --release --workspace --offline` (`13.94s`, exit code `0`).

### Step 13: Expanded Base Token Coverage & INR >= 1.0 Paper-Test Threshold
- Updated `.env` and `.env.example`: set `MIN_NET_PROFIT_INR=1.0` and expanded `TARGET_TOKENS` to `USDC`, `BRETT`, `DEGEN`, `TOSHI`, `AERO`, and `cbBTC`.
- Updated `crates/discovery/src/lib.rs`: lowered `MIN_WETH_RESERVE_WEI` to `0.01 WETH` and increased `MAX_FACTORY_SCAN` to `200`.
- Rebuilt `cargo build --release --workspace --offline` (`15.66s`, exit code `0`).

### Step 14: Parallelized Monitor Scanning & Clean HTTP Heartbeat
- Parallelized `scan_watchlist` in `crates/monitor/src/lib.rs` using `futures::future::join_all` across all pairs, directions, and loan sizes.
- Increased WS short-disconnect fallback window to `60s`, added `best_pair` + `best_spread_bps` to `Monitor HTTP heartbeat` every 5 polls, and set `WS_URL=` in `.env` for stable HTTP polling.
- Rebuilt `cargo build --release --workspace --offline` (`19.09s`, exit code `0`).

### Step 15: RPC Concurrency Cap & Slippage-Tuned Loan Sizes
- Added `tokio::sync::Semaphore` (`6` concurrent permits) to `scan_watchlist` in `crates/monitor/src/lib.rs` to prevent public RPC rate-limiting (`best_pair=none`).
- Updated `LOAN_SIZES_WEI` in `.env` and `.env.example` to `0.01 WETH` and `0.05 WETH` to reduce slippage on thin BaseSwap V2 pools.
- Rebuilt `cargo build --release --workspace --offline` (`18.11s`, exit code `0`).

### Step 16: 15:00 Cutoff & Paper-Test Final Result
- Stopped `cryp-arb-bot` (`PID 23852`, ran `14:48:14`–`15:00:10`, `CPU: 1.69s`) and verified all bot/anvil tasks stopped (`ALL_STOPPED`).
- Verified `trades_vda.csv` (`217` bytes, header only) and `trades.db` (`16,384` bytes): `0` trades logged, `INR 0.00` simulated net profit.

### Step 17: Uniswap V3 QuoterV2 Cross-Routing & >INR 100 Sweep Threshold
- Added Base Mainnet Uniswap V3 `QuoterV2` (`0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a`) and `SwapRouter02` (`0x2626664c2603336E57B271c5C0b26F421741e481`) to `crates/shared/src/config.rs`, `.env`, and `.env.example`.
- Updated `crates/discovery/src/lib.rs` so configured `TARGET_TOKENS` (including `cbBTC`) require only one active V2 pool when V3 Quoter is enabled.
- Updated `crates/monitor/src/lib.rs` to quote `V3(0.05% / 0.30%) -> V2` and `V2 -> V3(0.05% / 0.30%)` alongside `V2 <-> V2` using `Semaphore(6)` throttling.
- Updated `contracts/src/FlashArbExecutor.sol` and `contracts/test/FlashArbExecutor.t.sol` with `sweepThreshold`: 100% of profit stays in the operating contract when `netProfit <= sweepThreshold` (50/50 savings sweep triggers only when a single trade nets above threshold, e.g. > INR 100). Compiled cleanly (`SOLC_EXIT:0`).
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`40.79s`, exit code `0`).

### Step 18: First Live V3<->V2 Paper Trade Detected & Ledger Schema Fix
- Observed live Base Mainnet trade approved by `simulator` at `block=70632459` (`CFG_0`, `V2B->V3`): `gross_inr=2.71`, `tax_inr=0.85`, `gas_inr=0.05`, `net_inr=1.81`.
- Fixed `executor` crash (`table vda_trades has no column named symbol`) by adding legacy-table schema detection/migration in `crates/shared/src/ledger.rs` and clearing stale `trades.db` / `trades_vda.csv`.
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`32.22s`, exit code `0`).

### Step 19: Broadened 10-Token Watchlist & Faster Uniswap V2 Discovery
- Expanded `TARGET_TOKENS` in `.env` and `.env.example` to 10 Base Mainnet tokens: `USDC`, `BRETT`, `DEGEN`, `TOSHI`, `AERO`, `cbBTC`, `VIRTUAL`, `AIXBT`, `MORPHO`, and `WELL`.
- Updated `crates/discovery/src/lib.rs` (`MAX_FACTORY_SCAN = 50` on `FACTORY_A` Uniswap V2 when V3 Quoter is enabled) to discover newer active WETH pairs faster.
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`18.03s`, exit code `0`).

### Step 20: Aerodrome Finance + Uniswap V3 0.01% Tier + 0.005 WETH Micro-Sizing
- Added Base Mainnet `AERODROME_ROUTER` (`0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43`) and `AERODROME_FACTORY` (`0x420DD381b31aEf6683db6B902084cB0FFECe40Da`) to `crates/shared/src/config.rs`, `.env`, and `.env.example`.
- Updated `crates/monitor/src/lib.rs` with `IAeroRouter` quoting (`Aero <-> Uniswap V3` across `0.01%`, `0.05%`, `0.30%` fee tiers alongside `V3 <-> V2` and `V2 <-> V2`).
- Added `0.005 WETH` to `LOAN_SIZES_WEI` (`0.005`, `0.01`, `0.05 WETH`).
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`25.76s`, exit code `0`).

### Step 21: Multicall3 Batching, Aerodrome Slipstream CL, and Multi-DEX FlashArbExecutor
- Updated `contracts/src/FlashArbExecutor.sol` (`SOLC_EXIT:0`) with `executeArbitrageMulti` supporting `UniswapV2`, `UniswapV3` (`SwapRouter02`), `AerodromeV2`, and `AerodromeCL` (`Slipstream`).
- Added `MULTICALL3` (`0xcA11bde05977b3631167028862bE2a173976CA11`), `AERO_CL_QUOTER` (`0x254cF9E1E6e233aa1AC962CB9B05b2cfeAaE15b0`), `AERO_CL_ROUTER` (`0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5`), and `ENABLE_FACTORY_SCAN=false` to `crates/shared/src/config.rs`, `.env`, and `.env.example` with `POLL_INTERVAL_MS=2000`.
- Rewrote `crates/monitor/src/lib.rs` to batch all Leg 1 and Leg 2 quotes via `IMulticall3.aggregate3` (chunks of 80) across V2, Uniswap V3 (`0.01%`/`0.05%`/`0.30%`), Aerodrome V2, and Aerodrome Slipstream CL (`tickSpacing` `1`, `50`, `100`, `200`).
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`34.52s`, exit code `0`).

### Step 22: Multicall3 Chunk Size Tuning (Fix HTTP 429)
- Increased `MULTICALL_CHUNK_SIZE` from `80` to `250` in `crates/monitor/src/lib.rs` to keep RPC requests well below `https://mainnet.base.org`'s `25/second` rate limit.
- Rebuilt `cargo build --release --workspace --offline` (`56.53s`, exit code `0`).

### Step 23: Multicall3 80-Call Chunk + Semaphore(4) Pacing
- Observed `-32003: out of gas: gas required exceeds: 600000000` at `MULTICALL_CHUNK_SIZE = 250`.
- Updated `crates/monitor/src/lib.rs` to `MULTICALL_CHUNK_SIZE = 80` with `Semaphore(4)` and `120ms` pacing per chunk (avoiding both the 600M `eth_call` gas cap and the 25/s RPC rate limit).
- Rebuilt `cargo build --release --workspace --offline` (`59.89s`, exit code `0`).

### Step 24: Reverted to 39b959f (Continuous Profit Configuration)
- Reverted `Cargo.toml`, `.env.example`, `contracts/`, `crates/`, `bot/`, `scripts/`, and `README.md` back to `39b959f` (reverting experimental commits `8e7224b..ef83712`).
- Restored `.env` to `39b959f` parameters: 10 Base tokens, `LOAN_SIZES_WEI=0.01,0.1,0.5 WETH`, `MIN_NET_PROFIT_INR=1.0`, `POLL_INTERVAL_MS=2000`.
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`22.86s`, exit code `0`).

### Step 25: Low-Latency 4-Pair Focus & INR 0.50 Steady Cash-Flow Tuning
- Updated `crates/simulator/src/lib.rs` to skip the redundant `eth_estimateGas` RPC round-trip in `DRY_RUN=true` mode (`PAPER_FALLBACK_GAS_UNITS = 350_000`).
- Updated `.env` and `.env.example`: focused `TARGET_TOKENS` on the 4 highest-velocity Base tokens (`USDC`, `cbBTC`, `VIRTUAL`, `AERO`), set `LOAN_SIZES_WEI=0.05,0.1,0.25,0.5 WETH`, `MIN_NET_PROFIT_INR=0.50`, and `MAX_DAILY_REVERTS=2`.
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`17.24s`, exit code `0`).

### Step 26: Hybrid Free-Tier WS/HTTP Split (Stay Under Alchemy 30M CU/Month & 15 req/s)
- Updated `run_ws_monitor` in `crates/monitor/src/lib.rs` to use `WS_URL` strictly for `subscribe_blocks()` (`newHeads`) triggers and route all `Multicall3` `eth_call` batches through `RPC_URL` (`https://mainnet.base.org`), scanning every 2nd block (~4s).
- Updated `.env` with `RPC_URL=https://mainnet.base.org` and `WS_URL=wss://base-mainnet.g.alchemy.com/v2/<key>`.
- Rebuilt `cargo build --release --workspace --offline` (`54.13s`, exit code `0`).

### Step 27: Non-Blocking WebSocket Receiver (watch channel)
- Decoupled `sub.recv()` in `crates/monitor/src/lib.rs` into a dedicated `tokio::spawn` task feeding a `tokio::sync::watch` channel so `scan_watchlist` never stalls `alloy_pubsub`.
- Rebuilt `cargo build --release --workspace --offline` (`18.82s`, exit code `0`).

### Step 24: Multi-Hop Triangular Routing, Per-Block Deduplication, Scaled Sizing & Chainlink ETH/INR
- Generalized `contracts/src/FlashArbExecutor.sol` (`SOLC_EXIT:0`) with `executeArbitragePath` for N-hop / 3-hop triangular swaps across `UniswapV2`, `UniswapV3`, `AerodromeV2`, and `AerodromeCL`.
- Updated `crates/shared/src/types.rs` (`DexKind`, `SwapLegSpec`, `legs`, `path_tokens`, `eth_inr_rate`) and `crates/shared/src/config.rs` (`CHAINLINK_ETH_USD`, `USD_INR_RATE`).
- Updated `crates/monitor/src/lib.rs`: added 3-hop triangular routes (`WETH -> USDC -> cbBTC -> WETH` and reverse) and per-block, per-pair deduplication (emitting only the single highest-gain route).
- Updated `crates/simulator/src/lib.rs` and `crates/executor/src/lib.rs` to call `executeArbitragePath` with full `SwapLeg` structs, cache block gas prices, and refresh `eth_inr_rate` every 50 blocks from Chainlink `ETH/USD` (`0x71041dddad3595F9CEd3DcCFBe3D1F4b0a16Bb70`).
- Scaled `LOAN_SIZES_WEI` in `.env` and `.env.example` to `0.01`, `0.05`, `0.25`, `0.50 WETH`.
- Verified `cargo test --workspace --offline` (2 passed, 0 failed) and `cargo build --release --workspace --offline` (`24.49s`, exit code `0`).

### Step 25: 40-Call Multicall3 Chunk Tuning for 0.25–0.50 WETH Quotes
- Lowered `MULTICALL_CHUNK_SIZE` to `40` and pacing to `160ms` in `crates/monitor/src/lib.rs` so `0.25–0.50 WETH` `QuoterV2` tick-crossing simulations stay under the `600M` RPC `eth_call` gas cap.
- Rebuilt `cargo build --release --workspace --offline` (`22.36s`, exit code `0`).

### Step 26: Pruned Tick Spacings & 55-Call Multicall3 Speedup
- Removed `tickSpacing=200` and trimmed `LOAN_SIZES_WEI` to `0.01, 0.10, 0.50 WETH` in `.env` and `.env.example`.
- Set `MULTICALL_CHUNK_SIZE = 55` and `120ms` pacing in `crates/monitor/src/lib.rs`.
- Rebuilt `cargo build --release --workspace --offline` (`20.83s`, exit code `0`).

### Step 27: 3-Pair Focus, Scaled Loan Sizes (0.1–1.0 WETH) & 2s Cadence Pacing
- Focused `TARGET_TOKENS` in `.env` and `.env.example` on the 3 proven profit pairs (`USDC`, `cbBTC`, `VIRTUAL`) and scaled `LOAN_SIZES_WEI` to `0.10, 0.25, 0.50, 1.00 WETH` (100% free public RPC, no paid APIs).
- Updated `run_monitor` in `crates/monitor/src/lib.rs` to sleep `poll_interval_ms.saturating_sub(elapsed)` (`>= 200ms` floor) for tight 2-second block cadence.
- Verified `cargo test --workspace --offline` (`2` passed, `0` failed) and `cargo build --release --workspace --offline` (`23.35s`, exit code `0`).

### Step 28: Virtual Bankroll Tracking (`INITIAL_CAPITAL_INR=500`) & 2.0–3.0 WETH Flash Loan Scaling
- Added `initial_capital_inr` (`INITIAL_CAPITAL_INR=500.0`) to `crates/shared/src/config.rs`, `.env`, and `.env.example`.
- Updated `crates/executor/src/lib.rs` to log `wallet_balance_inr = initial_capital_inr + cumulative_true_net_profit_inr` on every recorded trade.
- Expanded `LOAN_SIZES_WEI` in `.env` and `.env.example` to `0.10, 0.25, 0.50, 1.00, 2.00, 3.00 WETH` (0% Balancer flash loan fee, 100% free public RPC).
- Verified `cargo test --workspace --offline` (`2` passed, `0` failed) and `cargo build --release --workspace --offline` (`22.14s`, exit code `0`).

### Step 29: Continuous Capital Compounding (`watch` Channel Loan Scaling)
- Wired a `tokio::sync::watch<f64>` channel from `bot/src/main.rs` (`starting_capital_inr = initial_capital_inr + cumulative_true_net_profit_inr`) between `crates/executor/src/lib.rs` and `crates/monitor/src/lib.rs`.
- Every recorded profit immediately updates `wallet_balance_inr` and scales `monitor`'s candidate flash loan sizes by `wallet_balance_inr / initial_capital_inr` (capped at `5.0 WETH`).
- Verified `cargo test --workspace --offline` (`2` passed, `0` failed) and `cargo build --release --workspace --offline` (`20.58s`, exit code `0`).


### Step 30: High-Frequency Low-Slippage Loan Ladder (0.01–0.25 WETH)
- Updated `LOAN_SIZES_WEI` in `.env` and `.env.example` to `0.01, 0.025, 0.05, 0.075, 0.10, 0.25 WETH` (`10000000000000000,25000000000000000,50000000000000000,75000000000000000,100000000000000000,250000000000000000`) based on `trades_vda.csv` showing 61 of 66 wins came from `0.01–0.10 WETH`.
- Kept `6` loan sizes so `Multicall3` batching stays at the same 2-second cadence with 100% free public RPC and continuous capital compounding active.

### Step 31: Lowered Net Profit Floor to INR 0.25 for Steady Quiet-Window Cash Flow
- Updated `MIN_NET_PROFIT_INR` from `1.0` to `0.25` in `.env` and `.env.example` so small `0.01–0.05 WETH` trades (`₹0.25–₹0.99` net after 30% VDA tax + 4% cess + `~₹0.02` L2 gas) execute during low-volatility windows instead of being filtered out.

### Step 32: Free-Forever Monetization & Latency Upgrade
- **Triangular Route Fix & Expansion (`crates/monitor/src/lib.rs`):** Replaced stale `"CFG_5"` symbol lookup with address-based lookups (`USDC`, `cbBTC`, `VIRTUAL`, `AERO`), fixing `WETH <-> USDC <-> cbBTC` and adding `WETH <-> USDC <-> AERO` and `WETH <-> USDC <-> VIRTUAL` 3-hop cycles.
- **PancakeSwap V3 & Balancer V2 `USDC` Flash Loans:** Added Base Mainnet PancakeSwap V3 (`QuoterV2` `0xbC203d7f83677c7ed3F7acEc959963E7F4ECC5C2`, `SmartRouter` `0x678Aa4bF4E210cf2166753e054d5b7c31cc7fa86`) cross-DEX routes (`1/5 bps`) and Balancer V2 0%-fee `USDC` flash-loan 2-hop routes (`100–1000 USDC`, `loan_decimals: 6`) across `cbBTC`, `VIRTUAL`, and `AERO`.
- **Every-Block Scanning & 2-Stage Dynamic Sizing:** Added `SCAN_EVERY_N_BLOCKS=1` (every 2s Base block while keeping Alchemy WS strictly on `newHeads` so CU usage stays ~500k/month, <2% of 30M free tier) and Stage 2 dynamic loan-size refinement (`0.6x`, `0.8x`, `1.25x`, `1.6x`, `2.0x`) via a single batched `Multicall3` pass on winning/near-winning routes, deduplicating by estimated post-tax INR net.
- **Executor Nonce/Gas Caching & Dual-RPC Fallback (`crates/executor/src/lib.rs`):** Cached wallet `nonce` in memory, attached `.gas_price(...)` and `.nonce(...)` to skip redundant pre-send RPC calls, and added `FALLBACK_RPC_URL` (`https://base-rpc.publicnode.com`) broadcast retry.
- **Tax-Efficiency Filter (`crates/simulator/src/lib.rs`, `crates/shared/src/tax.rs`):** Added `evaluate_inr_profitability_for_asset` (supporting both 18-decimal WETH and 6-decimal USDC flash loans) plus optional `MIN_SPREAD_BPS` and `MIN_NET_INR_PER_10K_TURNOVER` filters (default `0.0` in paper mode).
- Verified `cargo test --workspace --offline` (`2 passed, 0 failed`).

### Step 37: Made GitHub Repository Public
- Verified git history contains no Alchemy API key (`git log -S "alch_" --oneline` returned 0 matches) and `.env` remains gitignored.
- Changed `https://github.com/Krrish-Rebba/cryp` visibility to `PUBLIC` via `gh repo edit Krrish-Rebba/cryp --visibility public --accept-visibility-change-consequences` and verified `{"url":"https://github.com/Krrish-Rebba/cryp","visibility":"PUBLIC"}`.

### Step 38: Updated `README.md`
- Rewrote `README.md` to accurately document the current `22399a7` 4-worker Rust pipeline (`discovery`, `monitor`, `simulator`, `executor`, `shared`, `bot`), `FlashArbExecutor.sol`, Indian VDA tax equations (`31.2%` + `1% TDS`), verified Base Mainnet contract addresses, and setup/paper-trading instructions.

### Step 39: Full Repository & Git History Secret Audit
- Verified `git ls-files`: `.env`, `trades.db`, and `trades_vda.csv` are excluded/untracked.
- Scanned all tracked files and full git history (`git grep`, `git log --all`): confirmed zero API keys, zero GitHub/AWS tokens (`NO_MATCHES`), and only the public Foundry/Anvil default test key #0 (`0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80`) in `.env.example`.

### Step 40: Stopped Execution & Tagged Baseline Build as `main-1`
- Verified `cryp-arb-bot` process stopped (`STOPPED`).
- Created annotated git tag `main-1` marking this verified `22399a7`-based build as the baseline for QA sessions.

### Step 41: Full QA Remediation (Security, Execution Wiring, Honest Simulator, Ledger, Discovery & Hygiene)
- **Contract Security (`contracts/src/FlashArbExecutor.sol`, `contracts/test/FlashArbExecutor.t.sol`):**
  - Added `_activeLoanHash` (`keccak256(abi.encode(_asset, _amount, userData))`) in-flight verification in `_launchFlashLoan` and `receiveFlashLoan` to block unsolicited `vault.flashLoan(executor, ...)` drain attacks.
  - Added `approvedRouters` whitelist (`setApprovedRouter`) and `balanceOf` before/after delta accounting in `_executeSwap` (plus `forceApprove(leg.router, 0)` cleanup).
  - Added `test_AttackerCannotDrainViaVaultFlashLoanWithFakeRouter` and `test_UnapprovedRouterReverts` to `FlashArbExecutor.t.sol`; removed orphaned `FlashLoanArbitrage.sol` and `FlashLoanArbitrage.t.sol`.
  - Compiled `FlashArbExecutor.sol` with `solc 0.8.20 --optimize --via-ir` (`SOLC_EXIT:0`); note `forge test` could not run on this Windows host due to Foundry `os error 232` on the non-ASCII parent path.
- **Full `SwapLeg` Execution Wiring (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `crates/simulator/src/lib.rs`, `crates/executor/src/lib.rs`):**
  - Replaced `first_router`/`second_router` in `ArbitrageSignal` with `leg1: SwapLegSpec` and `leg2: SwapLegSpec` (`DexKind`, `router`, `factory`, `fee_or_tick_spacing`, `stable`) and wired `executeArbitrageMulti` in both `simulator` and `executor`.
  - Added `stable: false/true` Aerodrome V2 quoting, `IMulticall3::getBlockNumber()` atomic block-number capture, per-block/per-pair deduplication, elapsed-time-subtracted polling, and `shutdown_rx` pipeline termination on `MAX_DAILY_REVERTS`.
- **Honest Simulation, Base L1 Data Fee & EV Filter (`crates/simulator/src/lib.rs`):**
  - Added `get_code_at` check: when `CONTRACT_ADDRESS` is deployed, `eth_estimateGas` reverts reject the trade even in `DRY_RUN=true`; when undeployed in paper mode, uses deterministic `350_000` L2 gas + real Base `GasPriceOracle` (`0x420000000000000000000000000000000000000F`) `getL1Fee(calldata)` + Chainlink `ETH/USD` (`0x71041dddad3595F9CEd3DcCFBe3D1F4b0a16Bb70`) * `USD_INR_RATE`.
  - Added Expected-Value filter (`p_success * net_profit_inr - (1 - p_success) * total_gas_inr > 0`) and dynamic EIP-1559 priority fee bidding.
- **Audit-Grade Ledger (`crates/shared/src/ledger.rs`):**
  - Isolated `paper_trades` from live `vda_trades`, wrapped SQLite writes in `conn.transaction()`, stored money in integer paise (`i64`), added `record_revert_with_gas` (recording revert gas as a loss without reducing VDA tax liability), and reset TDS turnover per Indian Financial Year (`FY YYYY-YY`).
- **Discovery & Repo Hygiene (`crates/discovery/src/lib.rs`, `crates/shared/src/config.rs`, `bot/src/main.rs`, `.gitignore`, `.env.example`, `README.md`):**
  - Added V3 roundtrip honeypot/fee-on-transfer check so CL/V3-only pairs aren't dropped by the V2 reserve gate.
  - Removed Anvil default key #0 from `.env.example` and refused `DRY_RUN=false` if `PRIVATE_KEY` matches it; changed `MAX_GAS_GWEI` to `f64` (`0.5`).
  - Removed dead `bot/src/{config,logger,scanner,tax}.rs`, tracked `Cargo.lock` in git, and updated `README.md` fee-tier labels and risk wording.
- **Verification:** `cargo test --workspace --offline` (`6 passed, 0 failed`: 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --offline` (`38.34s`, exit code `0`).

### Step 42: Built 30-Day Historical Backtest & Priority-Fee Analyzer
- Added `scan_watchlist_at_block` (`BlockId::number`) in `crates/monitor/src/lib.rs` to replay the exact production `Multicall3` quoting logic at historical blocks.
- Created `bot/src/bin/backtest.rs` and `scripts/run_backtest.ps1` (`--days`, `--samples`, `--infra-cost-inr`): probes RPC archive depth (`head-10`, `1d`, `7d`, `30d`), replays sampled blocks, inspects block transaction priority fees (median & p90 gwei), queries Base `GasPriceOracle.getL1Fee` at each historical block, applies `31.2%` VDA tax, and outputs `Net INR` vs. `Infra Cost INR`.
- Verified `cargo test --workspace --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`24.61s`, exit code `0`).

### Step 43: Post-Audit Fixes (Solidity Test Braces, Signal-Age Cutoff, No Silent Zeros, Honest Backtest)
- **Solidity Test Syntax Fix (`contracts/test/FlashArbExecutor.t.sol`):** Removed the 2 stray trailing `}` lines (lines 194–195).
- **Stale-Signal Cutoff (`crates/shared/src/config.rs`, `crates/monitor/src/lib.rs`, `crates/simulator/src/lib.rs`, `crates/executor/src/lib.rs`, `bot/src/main.rs`):** Added `MAX_SIGNAL_AGE_BLOCKS=2` and wired `latest_block` via `tokio::sync::watch` so `simulator` and `executor` drop any signal older than 2 blocks before simulation/submission.
- **No Silent Zeros & Realistic Win-Rate Prior (`crates/simulator/src/lib.rs`, `crates/shared/src/ledger.rs`):**
  - `simulator` now rejects the trade if `GasPriceOracle.getL1Fee` fails or initial `CHAINLINK_ETH_USD` read fails (instead of falling back to `0` or a stale static rate).
  - Replaced the `0.70` prior in `VirtualLedger::live_fill_rate` with `PRIOR_WIN_RATE=0.05`.
- **Honest Backtest & Hygiene (`bot/src/bin/backtest.rs`, `scripts/run_backtest.ps1`, `crates/discovery/src/lib.rs`):**
  - Scaled sampled backtest results by `step`, applied `--win-rate` (default `0.05`) with failed-tx gas deduction, and defaulted `--infra-cost-inr` to `4000.0`.
  - Renamed `passes_v3_roundtrip_check` to `passes_v3_liquidity_check` and removed stray `bot/Cargo.lock`.
- **Verification:** `cargo test --workspace --locked --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`30.56s`, exit code `0`).

### Step 44: End-to-End Deploy/Whitelist Script, Chainlink Freshness, Backtest Sensitivity & CI
- **Deploy & Router Whitelist (`contracts/script/DeployFlashArbExecutor.s.sol`, `scripts/run_paper_test.ps1`):**
  - Created Foundry deployment script `DeployFlashArbExecutor` and updated `scripts/run_paper_test.ps1` to compile `FlashArbExecutor.sol`, deploy to Anvil fork, call `setApprovedRouter(router, true)` for all 5 Base DEX routers, and update `CONTRACT_ADDRESS` so `DRY_RUN=true` runs real `eth_estimateGas` revert checks.
- **Chainlink Freshness (`crates/simulator/src/lib.rs`):** Added `updatedAt` staleness check (`<= 3600s`) and `500`-block cache expiration on `CHAINLINK_ETH_USD` failures.
- **Backtest Win-Rate Sensitivity (`bot/src/bin/backtest.rs`):** Printed Expected Net INR & `STOP`/`POSITIVE` verdicts side-by-side at `1%`, `5%`, and `20%` win rates.
- **GitHub Actions CI (`.github/workflows/ci.yml`):** Added automated `cargo test --workspace --locked` and `forge test --force -vv` on every push and PR to `main`.
- **Verification:** `cargo test --workspace --locked --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`23.69s`, exit code `0`).

### Step 45: Fixed CI `forge-std` Install, `.env` Regex Anchor, `sweepThreshold` & Fork Clock Fallback
- **CI Workflow (`.github/workflows/ci.yml`):** Added `forge install foundry-rs/forge-std --no-git` in `contracts/` before `forge test --force -vv`.
- **Deploy & Script Defaults (`contracts/script/DeployFlashArbExecutor.s.sol`, `scripts/run_paper_test.ps1`):** Lowered default `sweepThreshold` from `1 ether` to `0.0005 ether` (~₹150, honoring `SWEEP_THRESHOLD_WEI`) and anchored `.env` replacements with `(?m)^CONTRACT_ADDRESS=.*` and `(?m)^RPC_URL=.*`.
- **Fork-Safe Chainlink Freshness (`crates/simulator/src/lib.rs`):** Added fallback to chain latest block timestamp (`eth_getBlockByNumber("latest")`) when wall-clock comparison exceeds 3600s, supporting pinned historical Anvil forks without extra live RPC overhead.
- **Verification:** `cargo test --workspace --locked --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`20.49s`, exit code `0`).

### Step 46: Pinned `forge-std` & GitHub Actions Versions in CI
- Pinned `foundry-rs/forge-std@v1.18.0` and explicit action/toolchain versions (`actions/checkout@v4.2.2`, `actions/setup-node@v4.1.0`, `foundry-toolchain@v1.0.2`) in `.github/workflows/ci.yml`.

### Step 47: Built Phase 0.2 Read-Only Historical MEV & Aave V3 Liquidation Evidence Collector
- Created `bot/src/bin/mev_evidence.rs` and `scripts/run_mev_evidence.ps1` (strictly read-only; never reads `PRIVATE_KEY` or sends transactions; preserves `DRY_RUN=true` and all safeguards).
- Scans Base Mainnet logs (`eth_getLogs` in 100-block chunks) for Aave V3 `LiquidationCall` (`0xA238Dd80C259a72e81d7e4664a9801593F98d1c5`), Balancer V2 `FlashLoan` (`0xBA12222222228d8Ba445958a75a0704d566BF2C8`), and `>= 2` SwapV2/SwapV3 transactions.
- Reconstructs ERC-20 `Transfer` deltas, queries `AaveProtocolDataProvider.getReserveConfigurationData` (`0x2d8A3C5677189723C4cB8873CfC9c8976FDF38AC`) for asset-specific liquidation bonus bps, classifies `CONFIRMED` / `ESTIMATED` / `UNKNOWN` / `REVERTED`, computes priority-fee percentiles & low-tip (`<0.01 gwei`) win counts, and exports to `mev_evidence.db` + `mev_evidence.csv`.
- Verified `cargo test --workspace --offline` (`8 passed, 0 failed`) and `cargo build --release --workspace --offline` (`33.09s`, exit code `0`).

### Step 48: Phase 0.2.1 — Evidence Collector P0/P1 Correctness Fixes (`bot/src/bin/mev_evidence.rs`)
- **P0 Canonical Event Signatures:** Moved `Swap` events into separate `IUniswapV2Pair` (`0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822`, matching UniV2 & AeroV2) and `IUniswapV3Pool` (`0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67`, matching UniV3 & Aero Slipstream CL) interfaces; added `IWETH9Events` (`Deposit`, `Withdrawal`) tracking.
- **P0 Honest Outcome Classification:** Replaced `CONFIRMED` / `ESTIMATED` / `UNKNOWN` with `POSITIVE_SINGLE_TOKEN_DELTA_ONLY`, `MIXED_TOKEN_DELTAS_OBSERVED`, `LIQUIDATION_EVENTS_OBSERVED`, `UNOBSERVABLE_OR_ZERO_DELTA`, and `REVERTED`; separated `observed_protocol_events`, `observed_token_deltas`, `reconstructed_gross_pnl_status`, `reconstructed_l2_fee_wei`, `reconstructed_l1_fee_wei`, and `estimated_net_pnl_status`.
- **P0 Reject Incomplete Gas Data:** Removed silent `unwrap_or(0)` on `base_fee_per_gas` and `getL1Fee`; unavailable fees record `"UNAVAILABLE"` and are excluded from priority-fee percentiles.
- **P1 Aave Parameter Integrity & Persistence:** Separated `historical_liquidation_bonus_bps` from `latest_fallback_bonus_bps` (`reserve_params_status`: `HISTORICAL_VERIFIED`, `PRUNED_LATEST_ONLY`, `UNAVAILABLE`), added `UNIQUE(tx_hash, collateral_asset, debt_asset, liquidator)` upsert, and added `collection_runs` tracking (`incomplete_ranges`, `rpc_errors`, `skipped_txs`).
- **Verification:** `cargo test --workspace --locked --offline` (`11 passed, 0 failed`, including 5 new tests in `mev_evidence.rs`) and `cargo build --release --workspace --offline` (`10.86s`, exit code `0`).

### Step 49: Phase 0.2.2 — Evidence Collector Reliability Fixes (`bot/src/bin/mev_evidence.rs`)
- **P0 SQLite Schema Migration (`PRAGMA user_version = 2`):** Added transactional, idempotent migrations from Phase 0.2 (`user_version = 0`) and Phase 0.2.1 (`user_version = 1`) to `user_version = 2`, preserving all existing `mev_transactions` and `aave_liquidations` rows.
- **P1 Priority-Fee Coverage by Category:** Included `MULTI_SWAP_TX` alongside `LIQUIDATION` and `FLASHLOAN_ARB`, reporting separate per-category and combined priority-fee statistics with an explicit caveat that included-transaction fees are not mempool bids.
- **P1 Fail-Closed Completeness Reporting:** Tracked `failed_log_ranges`, `failed_receipt_lookups`, `missing_blocks`, `incomplete_fee_txs`, `l1_oracle_errors`, and `rpc_errors` separately in `collection_runs`, printing `COMPLETE` or `INCOMPLETE` and suppressing conclusions when incomplete.
- **P1 Base L1 Fee Accounting:** Extracted actual `l1Fee` from Base `eth_getTransactionReceipt` raw JSON (`actual_l1_fee_wei`) separately from `GasPriceOracle.getL1Fee(tx_input)` (`estimated_l1_data_fee_wei`, `l1_fee_method`), keeping `reconstructed_l2_fee_wei` and `total_estimated_fee_wei` separate with `"UNAVAILABLE"` instead of `0`.
- **P1/P2 Candidate Classification & Required Fields:** Renamed `MULTI_DEX_SWAP` to `MULTI_SWAP_TX`, tracked `distinct_pool_count` & `distinct_pool_addresses` (`MULTIPLE_DISTINCT_POOLS` vs `MULTIPLE_SWAP_EVENTS_SAME_POOL`), and rejected missing `transaction_index` instead of `unwrap_or(0)`.
- **Verification:** `cargo test --workspace --locked --offline` (`13 passed, 0 failed`: 7 in `mev_evidence.rs`, 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`21.92s`, exit code `0`).

### Step 33: Latency Optimization (Pruned 30-bps V2/V3(3000) Routes & 2-Probe Coarse Scan)
- Identified from live run logs that expanding to ~1,230 routes slowed each `Multicall3` scan from ~1.5s to ~6.5s (skipping ~300 blocks per 10 scans).
- Pruned uncompetitive 30-bps V2/V3(3000)/AerodromeV2 routes on the 4 CL-dominated pairs in `crates/monitor/src/lib.rs`, reduced Stage 1 coarse probes to 2 sizes (`0.10` & `0.50 WETH`, `250` & `1000 USDC`) while letting Stage 2 dynamic sizing refine winning spreads, and tuned `MULTICALL_CHUNK_SIZE = 60`, `MAX_CONCURRENT_MULTICALLS = 6`, `40ms` pacing (~264 routes total).
- Verified `cargo test --workspace --offline` (`2 passed, 0 failed`) and `cargo build --release --workspace --offline` (`21.80s`, exit code `0`).

### Step 34: 1-Roundtrip Venue Matrix & 0.05 WETH Sweet-Spot Restructure
- Refactored `scan_watchlist` in `crates/monitor/src/lib.rs` into a 1-roundtrip venue matrix (`56` calls in a single `Multicall3` HTTP batch per block, `0ms` sleep when single-chunk), cutting normal-block scan latency by ~4x–5x.
- Restored `0.05 WETH` as the Stage 1 probe size (`LOAN_SIZES_WEI=0.05,0.10,0.25 WETH` in `.env` and `.env.example`), where AMM slippage is minimal (`-1.5` to `-2.5 bps` baseline instead of `-4` to `-6.2 bps`).
- Whenever any venue pair crosses `-0.8 bps` in the in-memory matrix, Stage 2 runs exact chained `QuoterV2` verification across `0.025–0.50 WETH` plus triangular (`WETH -> USDC -> cbBTC/VIRTUAL/AERO -> WETH`) and Balancer V2 `USDC` flash loans (`250, 1000 USDC`).
- Verified `cargo test --workspace --offline` (`2 passed, 0 failed`) and `cargo build --release --workspace --offline` (`20.95s`, exit code `0`, zero crate warnings).

### Step 35: Added `cbETH` & `USDbC` Pairs, `INR 0.25` Profit Floor & Near-Miss Logging
- Verified Base Mainnet `cbETH` (`0x2Ae3F1Ec7F1F5012CFEab0185bfc7aa3cf0DEc22`) and `USDbC` (`0xd9aAEc86B65D86f6A7B5B1b0c42FFA531710b6CA`) and added both to `TARGET_TOKENS` in `.env` and `.env.example` (expanding the 1-roundtrip matrix to 6 tight-spread pairs).
- Lowered `MIN_NET_PROFIT_INR` from `0.50` to `0.25` in `.env` and `.env.example` to capture quiet-window `₹0.25–₹0.49` trades.
- Added near-miss logging in `crates/simulator/src/lib.rs` when a positive post-tax trade falls below `MIN_NET_PROFIT_INR`.
- Verified `cargo test --workspace --offline` (`2 passed, 0 failed`) and `cargo build --release --workspace --offline` (`17.67s`, exit code `0`).

### Step 36: Reverted Codebase & `.env` to Commit `22399a7`
- Reverted `Cargo.toml`, `.env.example`, `contracts/`, `crates/`, and `bot/` back to commit `22399a7` (the exact 10-pair Multicall3 + Aerodrome CL configuration from `block=70787145..70787252`).
- Updated `.env` to match `22399a7` (`RPC_URL=https://mainnet.base.org`, `WS_URL=`, 10 Base tokens, `LOAN_SIZES_WEI=0.005,0.01,0.05 WETH`, `MIN_NET_PROFIT_INR=1.0`, `DRY_RUN=true`).
- Verified `cargo test --workspace --offline` (`2 passed, 0 failed`).

### Step 37: Made GitHub Repository Public
- Verified git history contains no Alchemy API key (`git log -S "alch_" --oneline` returned 0 matches) and `.env` remains gitignored.
- Changed `https://github.com/Krrish-Rebba/cryp` visibility to `PUBLIC` via `gh repo edit Krrish-Rebba/cryp --visibility public --accept-visibility-change-consequences` and verified `{"url":"https://github.com/Krrish-Rebba/cryp","visibility":"PUBLIC"}`.

### Step 38: Updated `README.md`
- Rewrote `README.md` to accurately document the current `22399a7` 4-worker Rust pipeline (`discovery`, `monitor`, `simulator`, `executor`, `shared`, `bot`), `FlashArbExecutor.sol`, Indian VDA tax equations (`31.2%` + `1% TDS`), verified Base Mainnet contract addresses, and setup/paper-trading instructions.

### Step 39: Full Repository & Git History Secret Audit
- Verified `git ls-files`: `.env`, `trades.db`, and `trades_vda.csv` are excluded/untracked.
- Scanned all tracked files and full git history (`git grep`, `git log --all`): confirmed zero API keys, zero GitHub/AWS tokens (`NO_MATCHES`), and only the public Foundry/Anvil default test key #0 (`0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80`) in `.env.example`.

### Step 40: Stopped Execution & Tagged Baseline Build as `main-1`
- Verified `cryp-arb-bot` process stopped (`STOPPED`).
- Created annotated git tag `main-1` marking this verified `22399a7`-based build as the baseline for QA sessions.

### Step 41: Full QA Remediation (Security, Execution Wiring, Honest Simulator, Ledger, Discovery & Hygiene)
- **Contract Security (`contracts/src/FlashArbExecutor.sol`, `contracts/test/FlashArbExecutor.t.sol`):**
  - Added `_activeLoanHash` (`keccak256(abi.encode(_asset, _amount, userData))`) in-flight verification in `_launchFlashLoan` and `receiveFlashLoan` to block unsolicited `vault.flashLoan(executor, ...)` drain attacks.
  - Added `approvedRouters` whitelist (`setApprovedRouter`) and `balanceOf` before/after delta accounting in `_executeSwap` (plus `forceApprove(leg.router, 0)` cleanup).
  - Added `test_AttackerCannotDrainViaVaultFlashLoanWithFakeRouter` and `test_UnapprovedRouterReverts` to `FlashArbExecutor.t.sol`; removed orphaned `FlashLoanArbitrage.sol` and `FlashLoanArbitrage.t.sol`.
  - Compiled `FlashArbExecutor.sol` with `solc 0.8.20 --optimize --via-ir` (`SOLC_EXIT:0`); note `forge test` could not run on this Windows host due to Foundry `os error 232` on the non-ASCII parent path.
- **Full `SwapLeg` Execution Wiring (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `crates/simulator/src/lib.rs`, `crates/executor/src/lib.rs`):**
  - Replaced `first_router`/`second_router` in `ArbitrageSignal` with `leg1: SwapLegSpec` and `leg2: SwapLegSpec` (`DexKind`, `router`, `factory`, `fee_or_tick_spacing`, `stable`) and wired `executeArbitrageMulti` in both `simulator` and `executor`.
  - Added `stable: false/true` Aerodrome V2 quoting, `IMulticall3::getBlockNumber()` atomic block-number capture, per-block/per-pair deduplication, elapsed-time-subtracted polling, and `shutdown_rx` pipeline termination on `MAX_DAILY_REVERTS`.
- **Honest Simulation, Base L1 Data Fee & EV Filter (`crates/simulator/src/lib.rs`):**
  - Added `get_code_at` check: when `CONTRACT_ADDRESS` is deployed, `eth_estimateGas` reverts reject the trade even in `DRY_RUN=true`; when undeployed in paper mode, uses deterministic `350_000` L2 gas + real Base `GasPriceOracle` (`0x420000000000000000000000000000000000000F`) `getL1Fee(calldata)` + Chainlink `ETH/USD` (`0x71041dddad3595F9CEd3DcCFBe3D1F4b0a16Bb70`) * `USD_INR_RATE`.
  - Added Expected-Value filter (`p_success * net_profit_inr - (1 - p_success) * total_gas_inr > 0`) and dynamic EIP-1559 priority fee bidding.
- **Audit-Grade Ledger (`crates/shared/src/ledger.rs`):**
  - Isolated `paper_trades` from live `vda_trades`, wrapped SQLite writes in `conn.transaction()`, stored money in integer paise (`i64`), added `record_revert_with_gas` (recording revert gas as a loss without reducing VDA tax liability), and reset TDS turnover per Indian Financial Year (`FY YYYY-YY`).
- **Discovery & Repo Hygiene (`crates/discovery/src/lib.rs`, `crates/shared/src/config.rs`, `bot/src/main.rs`, `.gitignore`, `.env.example`, `README.md`):**
  - Added V3 roundtrip honeypot/fee-on-transfer check so CL/V3-only pairs aren't dropped by the V2 reserve gate.
  - Removed Anvil default key #0 from `.env.example` and refused `DRY_RUN=false` if `PRIVATE_KEY` matches it; changed `MAX_GAS_GWEI` to `f64` (`0.5`).
  - Removed dead `bot/src/{config,logger,scanner,tax}.rs`, tracked `Cargo.lock` in git, and updated `README.md` fee-tier labels and risk wording.
- **Verification:** `cargo test --workspace --offline` (`6 passed, 0 failed`: 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --offline` (`38.34s`, exit code `0`).

### Step 42: Built 30-Day Historical Backtest & Priority-Fee Analyzer
- Added `scan_watchlist_at_block` (`BlockId::number`) in `crates/monitor/src/lib.rs` to replay the exact production `Multicall3` quoting logic at historical blocks.
- Created `bot/src/bin/backtest.rs` and `scripts/run_backtest.ps1` (`--days`, `--samples`, `--infra-cost-inr`): probes RPC archive depth (`head-10`, `1d`, `7d`, `30d`), replays sampled blocks, inspects block transaction priority fees (median & p90 gwei), queries Base `GasPriceOracle.getL1Fee` at each historical block, applies `31.2%` VDA tax, and outputs `Net INR` vs. `Infra Cost INR`.
- Verified `cargo test --workspace --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`24.61s`, exit code `0`).

### Step 43: Post-Audit Fixes (Solidity Test Braces, Signal-Age Cutoff, No Silent Zeros, Honest Backtest)
- **Solidity Test Syntax Fix (`contracts/test/FlashArbExecutor.t.sol`):** Removed the 2 stray trailing `}` lines (lines 194–195).
- **Stale-Signal Cutoff (`crates/shared/src/config.rs`, `crates/monitor/src/lib.rs`, `crates/simulator/src/lib.rs`, `crates/executor/src/lib.rs`, `bot/src/main.rs`):** Added `MAX_SIGNAL_AGE_BLOCKS=2` and wired `latest_block` via `tokio::sync::watch` so `simulator` and `executor` drop any signal older than 2 blocks before simulation/submission.
- **No Silent Zeros & Realistic Win-Rate Prior (`crates/simulator/src/lib.rs`, `crates/shared/src/ledger.rs`):**
  - `simulator` now rejects the trade if `GasPriceOracle.getL1Fee` fails or initial `CHAINLINK_ETH_USD` read fails (instead of falling back to `0` or a stale static rate).
  - Replaced the `0.70` prior in `VirtualLedger::live_fill_rate` with `PRIOR_WIN_RATE=0.05`.
- **Honest Backtest & Hygiene (`bot/src/bin/backtest.rs`, `scripts/run_backtest.ps1`, `crates/discovery/src/lib.rs`):**
  - Scaled sampled backtest results by `step`, applied `--win-rate` (default `0.05`) with failed-tx gas deduction, and defaulted `--infra-cost-inr` to `4000.0`.
  - Renamed `passes_v3_roundtrip_check` to `passes_v3_liquidity_check` and removed stray `bot/Cargo.lock`.
- **Verification:** `cargo test --workspace --locked --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`30.56s`, exit code `0`).

### Step 44: End-to-End Deploy/Whitelist Script, Chainlink Freshness, Backtest Sensitivity & CI
- **Deploy & Router Whitelist (`contracts/script/DeployFlashArbExecutor.s.sol`, `scripts/run_paper_test.ps1`):**
  - Created Foundry deployment script `DeployFlashArbExecutor` and updated `scripts/run_paper_test.ps1` to compile `FlashArbExecutor.sol`, deploy to Anvil fork, call `setApprovedRouter(router, true)` for all 5 Base DEX routers, and update `CONTRACT_ADDRESS` so `DRY_RUN=true` runs real `eth_estimateGas` revert checks.
- **Chainlink Freshness (`crates/simulator/src/lib.rs`):** Added `updatedAt` staleness check (`<= 3600s`) and `500`-block cache expiration on `CHAINLINK_ETH_USD` failures.
- **Backtest Win-Rate Sensitivity (`bot/src/bin/backtest.rs`):** Printed Expected Net INR & `STOP`/`POSITIVE` verdicts side-by-side at `1%`, `5%`, and `20%` win rates.
- **GitHub Actions CI (`.github/workflows/ci.yml`):** Added automated `cargo test --workspace --locked` and `forge test --force -vv` on every push and PR to `main`.
- **Verification:** `cargo test --workspace --locked --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`23.69s`, exit code `0`).

### Step 45: Fixed CI `forge-std` Install, `.env` Regex Anchor, `sweepThreshold` & Fork Clock Fallback
- **CI Workflow (`.github/workflows/ci.yml`):** Added `forge install foundry-rs/forge-std --no-git` in `contracts/` before `forge test --force -vv`.
- **Deploy & Script Defaults (`contracts/script/DeployFlashArbExecutor.s.sol`, `scripts/run_paper_test.ps1`):** Lowered default `sweepThreshold` from `1 ether` to `0.0005 ether` (~₹150, honoring `SWEEP_THRESHOLD_WEI`) and anchored `.env` replacements with `(?m)^CONTRACT_ADDRESS=.*` and `(?m)^RPC_URL=.*`.
- **Fork-Safe Chainlink Freshness (`crates/simulator/src/lib.rs`):** Added fallback to chain latest block timestamp (`eth_getBlockByNumber("latest")`) when wall-clock comparison exceeds 3600s, supporting pinned historical Anvil forks without extra live RPC overhead.
- **Verification:** `cargo test --workspace --locked --offline` (`6 passed, 0 failed`) and `cargo build --release --workspace --offline` (`20.49s`, exit code `0`).

### Step 46: Pinned `forge-std` & GitHub Actions Versions in CI
- Pinned `foundry-rs/forge-std@v1.18.0` and explicit action/toolchain versions (`actions/checkout@v4.2.2`, `actions/setup-node@v4.1.0`, `foundry-toolchain@v1.0.2`) in `.github/workflows/ci.yml`.

### Step 47: Built Phase 0.2 Read-Only Historical MEV & Aave V3 Liquidation Evidence Collector
- Created `bot/src/bin/mev_evidence.rs` and `scripts/run_mev_evidence.ps1` (strictly read-only; never reads `PRIVATE_KEY` or sends transactions; preserves `DRY_RUN=true` and all safeguards).
- Scans Base Mainnet logs (`eth_getLogs` in 100-block chunks) for Aave V3 `LiquidationCall` (`0xA238Dd80C259a72e81d7e4664a9801593F98d1c5`), Balancer V2 `FlashLoan` (`0xBA12222222228d8Ba445958a75a0704d566BF2C8`), and `>= 2` SwapV2/SwapV3 transactions.
- Reconstructs ERC-20 `Transfer` deltas, queries `AaveProtocolDataProvider.getReserveConfigurationData` (`0x2d8A3C5677189723C4cB8873CfC9c8976FDF38AC`) for asset-specific liquidation bonus bps, classifies `CONFIRMED` / `ESTIMATED` / `UNKNOWN` / `REVERTED`, computes priority-fee percentiles & low-tip (`<0.01 gwei`) win counts, and exports to `mev_evidence.db` + `mev_evidence.csv`.
- Verified `cargo test --workspace --offline` (`8 passed, 0 failed`) and `cargo build --release --workspace --offline` (`33.09s`, exit code `0`).

### Step 48: Phase 0.2.1 — Evidence Collector P0/P1 Correctness Fixes (`bot/src/bin/mev_evidence.rs`)
- **P0 Canonical Event Signatures:** Moved `Swap` events into separate `IUniswapV2Pair` (`0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822`, matching UniV2 & AeroV2) and `IUniswapV3Pool` (`0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67`, matching UniV3 & Aero Slipstream CL) interfaces; added `IWETH9Events` (`Deposit`, `Withdrawal`) tracking.
- **P0 Honest Outcome Classification:** Replaced `CONFIRMED` / `ESTIMATED` / `UNKNOWN` with `POSITIVE_SINGLE_TOKEN_DELTA_ONLY`, `MIXED_TOKEN_DELTAS_OBSERVED`, `LIQUIDATION_EVENTS_OBSERVED`, `UNOBSERVABLE_OR_ZERO_DELTA`, and `REVERTED`; separated `observed_protocol_events`, `observed_token_deltas`, `reconstructed_gross_pnl_status`, `reconstructed_l2_fee_wei`, `reconstructed_l1_fee_wei`, and `estimated_net_pnl_status`.
- **P0 Reject Incomplete Gas Data:** Removed silent `unwrap_or(0)` on `base_fee_per_gas` and `getL1Fee`; unavailable fees record `"UNAVAILABLE"` and are excluded from priority-fee percentiles.
- **P1 Aave Parameter Integrity & Persistence:** Separated `historical_liquidation_bonus_bps` from `latest_fallback_bonus_bps` (`reserve_params_status`: `HISTORICAL_VERIFIED`, `PRUNED_LATEST_ONLY`, `UNAVAILABLE`), added `UNIQUE(tx_hash, collateral_asset, debt_asset, liquidator)` upsert, and added `collection_runs` tracking (`incomplete_ranges`, `rpc_errors`, `skipped_txs`).
- **Verification:** `cargo test --workspace --locked --offline` (`11 passed, 0 failed`, including 5 new tests in `mev_evidence.rs`) and `cargo build --release --workspace --offline` (`10.86s`, exit code `0`).

### Step 49: Phase 0.2.2 — Evidence Collector Reliability Fixes (`bot/src/bin/mev_evidence.rs`)
- **P0 SQLite Schema Migration (`PRAGMA user_version = 2`):** Added transactional, idempotent migrations from Phase 0.2 (`user_version = 0`) and Phase 0.2.1 (`user_version = 1`) to `user_version = 2`, preserving all existing `mev_transactions` and `aave_liquidations` rows.
- **P1 Priority-Fee Coverage by Category:** Included `MULTI_SWAP_TX` alongside `LIQUIDATION` and `FLASHLOAN_ARB`, reporting separate per-category and combined priority-fee statistics with an explicit caveat that included-transaction fees are not mempool bids.
- **P1 Fail-Closed Completeness Reporting:** Tracked `failed_log_ranges`, `failed_receipt_lookups`, `missing_blocks`, `incomplete_fee_txs`, `l1_oracle_errors`, and `rpc_errors` separately in `collection_runs`, printing `COMPLETE` or `INCOMPLETE` and suppressing conclusions when incomplete.
- **P1 Base L1 Fee Accounting:** Extracted actual `l1Fee` from Base `eth_getTransactionReceipt` raw JSON (`actual_l1_fee_wei`) separately from `GasPriceOracle.getL1Fee(tx_input)` (`estimated_l1_data_fee_wei`, `l1_fee_method`), keeping `reconstructed_l2_fee_wei` and `total_estimated_fee_wei` separate with `"UNAVAILABLE"` instead of `0`.
- **P1/P2 Candidate Classification & Required Fields:** Renamed `MULTI_DEX_SWAP` to `MULTI_SWAP_TX`, tracked `distinct_pool_count` & `distinct_pool_addresses` (`MULTIPLE_DISTINCT_POOLS` vs `MULTIPLE_SWAP_EVENTS_SAME_POOL`), and rejected missing `transaction_index` instead of `unwrap_or(0)`.
- **Verification:** `cargo test --workspace --locked --offline` (`13 passed, 0 failed`: 7 in `mev_evidence.rs`, 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`21.92s`, exit code `0`).


### Step 50: Phase 0.2.2.1 — Completeness Gate, Migration Regression, and CSV Semantics (`bot/src/bin/mev_evidence.rs`, `scripts/run_mev_evidence.ps1`)
- **Completeness Gate (P0):** Extended `compute_completeness_status()` to fail closed on `incomplete_fee_txs`, `l1_oracle_errors`, and `skipped_txs` (including missing required receipt `block_number` / `transaction_index` via `extract_required_receipt_coords`) in addition to `failed_log_ranges`, `failed_receipt_lookups`, `missing_blocks`, and `rpc_errors`. Documented exact `COMPLETE` definition in `compute_completeness_status()`: unavailable `actual_l1_fee_wei` alone is not fatal when a valid `ORACLE_GETL1FEE_CALLDATA_ESTIMATE` is available and `l1_oracle_errors == 0`.
- **Migration Regression & Partial Migration Safety (P1):** Fixed `init_db` so partially migrated `collection_runs` tables complete all missing v2 columns, copied legacy `incomplete_ranges` into `failed_log_ranges`, and normalized `MULTI_DEX_SWAP` to `MULTI_SWAP_TX` in Phase 0.2.1 -> 0.2.2 upgrades. Added regression tests for Phase 0.2.1 -> 0.2.2 migration, idempotency, and partially migrated schemas.
- **CSV Export Semantics (P1):** Switched default CSV output to per-run filenames (`mev_evidence_<started_utc>_<from_block>_<to_block>.csv`) via `resolve_csv_output_path()`, and refused silent overwrites on explicit `--out-csv` unless `--overwrite-csv` is passed. Updated `scripts/run_mev_evidence.ps1` to omit `--out-csv` by default.
- **Verification:** `cargo test --workspace --locked --offline` (`16 passed, 0 failed`: 10 in `mev_evidence.rs`, 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`10.95s`, exit code `0`).


### Step 51: Phase 0.2.2.2 — Final Completeness Semantics Audit (`bot/src/bin/mev_evidence.rs`)
- **Base L1 Fee Fallback Accounting:** Updated `main` and added `resolve_l1_fee_accounting()` so `GasPriceOracle.getL1Fee()` is only called when receipt `l1Fee` (`actual_l1_fee_wei`) is unavailable. When receipt `l1Fee` is present, `l1_fee_method = RECEIPT_L1_FEE` and `l1_oracle_errors` is never incremented. When receipt `l1Fee` is absent and `getL1Fee()` succeeds, it is stored separately in `estimated_l1_data_fee_wei` as `ORACLE_GETL1FEE_CALLDATA_ESTIMATE`; if `getL1Fee()` fails or both sources are unavailable, `incomplete_fee_txs` (and `l1_oracle_errors` when the oracle fallback failed) marks the run `INCOMPLETE`.
- **Aave Historical-Parameter Completeness:** Added `resolve_aave_reserve_params()` and `compute_aave_param_completeness()`, preserving `HISTORICAL_VERIFIED`, `PRUNED_LATEST_ONLY`, and `UNAVAILABLE` without counting expected archive-pruning fallback as generic `rpc_errors`. Added `aave_pruned_fallback_count`, `aave_param_unavailable_count`, and `aave_param_completeness` (`NO_LIQUIDATIONS_OBSERVED`, `HISTORICALLY_COMPLETE`, `PARTIAL_PRUNED_LATEST_ONLY`, `INCOMPLETE_UNAVAILABLE`) to `collection_runs` (schema `CURRENT_SCHEMA_VERSION = 3`).
- **Verification:** `cargo test --workspace --locked --offline` (`18 passed, 0 failed`: 12 in `mev_evidence.rs`, 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`10.75s`, exit code `0`).


### Step 52: Phase 0.2.2.3 — Aave Historical Lookup Failure Classification (`bot/src/bin/mev_evidence.rs`)
- **Historical RPC Error Classification:** Added `HistoricalLookupFailure` (`ConfirmedArchivePruned`, `UnknownCause`) and `classify_historical_rpc_error()` so `PRUNED_LATEST_ONLY` is only assigned when the RPC error positively identifies archive pruning (`missing trie node`, `state has been pruned`, `historical state is not available`, `state not available`, `old data not available`). Transient/unknown historical lookup failures with a valid latest fallback are now classified as `HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE`.
- **Counters & Completeness Statuses:** Added `aave_lookup_failed_latest_count` to `collection_runs` (bumping `CURRENT_SCHEMA_VERSION = 4`) and updated `compute_aave_param_completeness()` to distinguish `NO_LIQUIDATIONS_OBSERVED`, `HISTORICALLY_COMPLETE`, `PARTIAL_HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE`, `PARTIAL_CONFIRMED_ARCHIVE_PRUNED`, and `INCOMPLETE_UNAVAILABLE` separately from overall transaction/fee `completeness_status`.
- **Migration Safety:** Updated Phase 0.2 `LATEST_FALLBACK` migration to map to `HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE` instead of `PRUNED_LATEST_ONLY`, while preserving all existing `aave_liquidations` rows without relabeling prior rows as confirmed archive pruning.
- **Verification:** `cargo test --workspace --locked --offline` (`18 passed, 0 failed`: 12 in `mev_evidence.rs`, 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`11.08s`, exit code `0`).


### Step 53: Phase 0.3 — Legacy Migration Fix & First Historical Evidence Runs (`mev_evidence.db`, `mev_evidence_*.csv`)
- **Legacy Migration Fix (`CURRENT_SCHEMA_VERSION = 5`):** Reclassified pre-v5 `aave_liquidations` rows with unverified `PRUNED_LATEST_ONLY` to `HISTORICAL_LOOKUP_FAILED_LATEST_AVAILABLE` and migrated pre-v5 `collection_runs` `aave_pruned_fallback_count` into `aave_lookup_failed_latest_count`. Added `test_pre_v5_pruned_latest_only_rows_reclassified_to_neutral` (`19 passed, 0 failed` workspace tests; release build `11.39s`).
- **500-Block Historical Evidence Runs (Capital Deployed = ₹0, Read-Only):**
  1. `https://mainnet.base.org` (`72947740..72948239`, `mev_evidence_1797780023_72947740_72948239.csv`): `completeness_status = INCOMPLETE`, `aave_param_completeness = NO_LIQUIDATIONS_OBSERVED`, `Transactions Saved = 0`, `rpc_errs = 20`. **Diagnosis:** Public endpoint returned HTTP 429 (`-32011: request limit reached`) on all 20 `eth_getLogs` calls.
  2. `https://base-rpc.publicnode.com` (`72947811..72948310`, `mev_evidence_1797780038_72947811_72948310.csv`): `completeness_status = INCOMPLETE`, `aave_param_completeness = NO_LIQUIDATIONS_OBSERVED`, `Transactions Saved = 0`, `rpc_errs = 10`. **Diagnosis:** `LiquidationCall` and `FlashLoan` `eth_getLogs` succeeded (0 events), but `Swap` `eth_getLogs` failed on all 5 chunks with `-32701: Please specify an address in your request`.
  3. `https://base.drpc.org` (`72947878..72948377`, `mev_evidence_1797780051_72947878_72948377.csv`): `completeness_status = INCOMPLETE`, `aave_param_completeness = NO_LIQUIDATIONS_OBSERVED`, `Transactions Saved = 17` (all `MULTI_SWAP_TX`: 16 `MULTIPLE_DISTINCT_POOLS`, 1 `MULTIPLE_SWAP_EVENTS_SAME_POOL`; 0 Aave liquidations, 0 Balancer flash loans), `skipped = 143`, `receipt_errs = 143`, `missing_blocks = 3`, `l1_oracle_errs = 1`, `rpc_errs = 2`, `fee_unavailable = 4`. **Diagnosis:** `drpc.org` served the first 400 blocks of `eth_getLogs` and 17 full receipts/txs before hitting HTTP 429 (`code 15: You reached Public endpoint rate limit`) on the final 100-block `Swap` chunk and 143 queued receipt lookups.
- **Measured Partial Observations (`base.drpc.org`, n=14 valid-baseFee `MULTI_SWAP_TX`):** Priority fees `min=0.0000`, `med=0.0012`, `p90=0.0077`, `max=0.3552` gwei (`13/14 < 0.01 gwei`). L1 fees: 15/17 had `RECEIPT_L1_FEE` (`978,214,209` to `5,199,900,138` wei), 1/17 had `ORACLE_GETL1FEE_CALLDATA_ESTIMATE` (`1,428,572,905` wei), 1/17 was `UNAVAILABLE`. Net economic profitability remains `UNOBSERVED` without historical prices and internal state.


### Step 54: Phase 0.3 Complete Dataset — Swap Registry Compatibility, Retry/Backoff, Resume Checkpoints, and Verified 500-Block Run
- **Provider-Compatible Swap Scanning & Retry/Resume (`bot/src/bin/mev_evidence.rs`, `scripts/run_mev_evidence.ps1`):**
  - Added `--swap-scope <all|registry>` (resolving Base's canonical Uniswap V2/V3 and Aerodrome V2/CL factories for `WETH`/`USDC` paired with `USDC`, `cbBTC`, `AERO`, `VIRTUAL`, `cbETH`, `USDbC` into 10-address batches to satisfy PublicNode's 10-address filter cap) and recorded `swap_scope` in `collection_runs`.
  - Added exponential backoff (`retry_rpc_call`: 4 retries, `500ms..4000ms`) for 429/transient errors without masking exhausted failures, plus `--chunk-blocks` and `--resume` backed by `scan_checkpoints` and `scan_candidates` (schema `CURRENT_SCHEMA_VERSION = 6`).
- **Complete 500-Block Evidence Run (`72947878..72948377` on `https://base-rpc.publicnode.com`):**
  - Output CSV: `mev_evidence_1797780795_72947878_72948377.csv`, SQLite DB: `mev_evidence.db`.
  - `swap_scope = VALIDATED_POOL_REGISTRY:97_POOLS`, `completeness_status = COMPLETE`, `aave_param_completeness = NO_LIQUIDATIONS_OBSERVED` (`skipped=0, receipt_errs=0, missing_blocks=0, l1_oracle_errs=0, rpc_errs=0, fee_unavailable=0`).
  - Saved **12 `MULTI_SWAP_TX`** (11 `MULTIPLE_DISTINCT_POOLS`, 1 `MULTIPLE_SWAP_EVENTS_SAME_POOL`; 0 Aave liquidations, 0 Balancer flash loans).
  - Observed priority fees (n=12): `min=0.0001`, `med=0.0010`, `p90=0.0020`, `max=0.0604` gwei (`11/12 < 0.01 gwei`). Actual `RECEIPT_L1_FEE` present for all 12/12 (`701,775,797` to `19,442,227,535` wei).
- **Verification:** `cargo test --workspace --locked --offline` (`20 passed, 0 failed`: 14 in `mev_evidence.rs`, 2 in `monitor`, 3 in `shared`, 1 in `simulator`), `cargo build --release --workspace --locked --offline` (`13.93s`).


### Step 55: Phase 0.3.1 — Registry Discovery Completeness Audit (`bot/src/bin/mev_evidence.rs`)
- **Per-Protocol Factory Lookup Tracking:** Added `RegistryDiscoveryState`, `RegistryProtocolStats`, and `RegistryLookupFailure` to track attempted, succeeded, and failed factory lookups separately across `Uniswap V2`, `Uniswap V3`, `Aerodrome V2`, and `Aerodrome Slipstream CL`.
- **Fail-Closed Registry & Overall Completeness:** Added `registry_completeness_status` (`COMPLETE`, `INCOMPLETE`, or `NOT_APPLICABLE` for `--swap-scope all`), `registry_attempted_lookups`, `registry_succeeded_lookups`, and `registry_failed_lookups` to `collection_runs`, plus a new `registry_discovery_failures` table (`CURRENT_SCHEMA_VERSION = 7`) persisting protocol, token pair, fee/stable/tickSpacing params, and RPC error message. In `--swap-scope registry`, any failed factory lookup after retries marks both `registry_completeness_status` and overall `completeness_status` as `INCOMPLETE`.
- **Verification:** `cargo test --workspace --locked --offline` (`21 passed, 0 failed`: 15 in `mev_evidence.rs` including `test_registry_discovery_completeness_and_persistence`, 2 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`20.64s`, exit code `0`). Existing `mev_evidence.db` and 500-block CSVs were left unmodified.


### Step 56: Phase 0.3.1 Edge-Case Fix — Require `registry_attempted_lookups > 0` in Overall Completeness (`bot/src/bin/mev_evidence.rs`)
- **Completeness Invariant Alignment:** Updated `compute_completeness_status()` to accept `use_registry_scope: bool` and `registry_attempted_lookups: u64`, enforcing `registry_attempted_lookups > 0 && registry_failed_lookups == 0` whenever `--swap-scope registry` is active so zero attempted lookups cannot produce `completeness_status = COMPLETE`.
- **Regression Coverage:** Added zero-attempted-lookup assertions in `test_completeness_status_fails_closed_and_category_stats_stay_separate` and `test_registry_discovery_completeness_and_persistence`.
- **Verification:** `cargo test --workspace --locked --offline` (`21 passed, 0 failed`) and `cargo build --release --workspace --locked --offline` (`14.14s`, exit code `0`).


### Step 57: Real-Time Opportunity Detection, Cheap Pre-Filtering, and Non-Blocking Latency Telemetry (`shared`, `monitor`, `simulator`, `bot`)
- **Stage Latency Instrumentation (`crates/shared/src/types.rs`):** Added `detected_at: Instant`, `ingest_to_detect_us: u64` to `ArbitrageSignal`, and `PipelineTelemetryEvent` (`BlockScanned`, `SignalFilteredOut`, `SignalSimulated`).
- **Cheap Profitability Pre-Filter (`crates/monitor/src/lib.rs`):** Added `passes_cheap_prefilter()` to drop zero-edge and sub-gas/sub-tax-floor candidates in memory before RPC-heavy simulation (`eth_estimateGas` + L1 oracle + Chainlink), while measuring `scan_us` and WebSocket `ingest_to_detect_us`.
- **Simulation Latency & Non-Blocking Background Telemetry (`crates/simulator/src/lib.rs`, `bot/src/main.rs`):** Measured `sim_us` and `end_to_end_us` in `simulator` and spawned a detached `LatencyTelemetryAggregator` background worker fed via `try_send` so telemetry never blocks detection, simulation, or execution. Kept `mev_evidence` as an independent research subsystem and kept `DRY_RUN=true` / ₹0 deployed capital.
- **Verification:** `cargo test --workspace --locked --offline` (`23 passed, 0 failed`: 1 in `main.rs`, 15 in `mev_evidence.rs`, 3 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`36.52s`, exit code `0`).


### Step 58: Phase 0.5.1 — Detection Integrity, Honest Stage Timings, and Telemetry Accounting (`shared`, `monitor`, `simulator`, `bot`)
- **Block Delivery Integrity (`crates/monitor/src/lib.rs`):** Replaced the `watch` block-header handoff in `run_ws_monitor` with a bounded `mpsc::channel(64)` (`BlockHeaderEvent`) + explicit overflow drop counter (`block_queue_dropped`) and `BlockDeliveryTracker` tracking duplicates, out-of-order headers, gaps, and bounded catch-up recovery (`MAX_RECOVERY_BLOCKS_PER_GAP = 3`, marking recovered historical scans with `is_recovery = true`).
- **Honest Stage Timings (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `crates/simulator/src/lib.rs`):** Separated `ws_rx_to_consume_us: Option<u64>`, `consume_to_scan_start_us`, `rpc_quote_us`, `rate_limit_sleep_us` (120 ms multicall pacing isolated from RPC and CPU timings), `route_compute_us` (CPU-only), `prefilter_us` (CPU-only), `ingest_to_candidate_us: Option<u64>`, `signal_queue_wait_us`, `sim_us`, and `total_header_to_sim_us: Option<u64>`.
- **Permissive Pre-Filter (`crates/monitor/src/lib.rs`):** Replaced the hard-coded 31.2% tax literal with `shared::tax::POST_TAX_RETENTION`, added `evaluate_cheap_prefilter()` returning structured `PrefilterDecision` reasons (`ZERO_OR_NEGATIVE_GROSS`, `BELOW_LOWER_BOUND_FLOOR`, `PASSED`), and avoided rejecting candidates when optional `eth_inr_rate` is unavailable.
- **Queue & Telemetry Integrity (`bot/src/main.rs`, `crates/shared/src/types.rs`):** Added `TelemetryCounters` (`attempted`, `delivered`, `dropped`), signal queue occupancy/backpressure tracking, stale-signal tracking, and nearest-rank `p50/p90/p95/p99/max` percentiles with `Option` return for empty sample sets.
- **Verification:** `cargo test --workspace --locked --offline` (`25 passed, 0 failed`: 2 in `main.rs`, 15 in `mev_evidence.rs`, 4 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`30.54s`, exit code `0`).


### Step 59: Phase 0.5.2 — Close Block-Recovery Integrity Defects (`crates/monitor/src/lib.rs`, `bot/src/main.rs`)
- **Defect 1 Fixed (Recovery Failure Accounting & Bounded Retries):** Replaced `let _ = scan_watchlist(...).await` with `recover_missed_blocks_with()` (`MAX_RECOVERY_RETRIES = 2`, 3 attempts total per missed block at exact `BlockId::number(missed)`). Separated `recovery_attempts`, `recovery_successes`, `recovery_failures`, and `failed_recovery_blocks` in `BlockDeliveryTracker`, incrementing `recovery_successes` only on actual scan success and recording exhausted blocks in `unrecovered_blocks_total` + `RECOVERY_FAILED` telemetry.
- **Defect 2 Fixed (Out-of-Order Headers Discarded from Real-Time Path):** `BlockDeliveryAction::ProcessOutOfOrder` now emits `OUT_OF_ORDER_HEADER` telemetry and `continue`s without updating `latest_block_tx` or entering the real-time `None` (`latest`) scan path. `BlockDeliveryTracker::last_seen_block` remains strictly monotonic.
- **Verification:** `cargo test --workspace --locked --offline` (`26 passed, 0 failed`: 5 in `monitor` including `test_recovery_retries_failures_and_exact_block_id`, 2 in `main.rs`, 15 in `mev_evidence.rs`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`26.92s`, exit code `0`).


### Step 60: Phase 0.6 — Read-Only Shadow Validation (`DRY_RUN=true`, ₹0 Deployed Capital)
- **Run Window:** `2026-12-20T16:27:01Z` to `2026-12-20T16:30:15Z` (~180s active polling, blocks `72968344..72969123`, `rpc=https://mainnet.base.org`, `ws=None`, `pairs=10`, `min_net_inr=1.0`, `dry_run=true`).
- **Detection & Block Coverage:**
  - HTTP polling mode (`ws=None` in `.env`) completed **35 polls** (~4.5s/poll) across a 779-block span (`72968344..72969123`).
  - Telemetry snapshot at `poll=20`: `realtime_blocks=20`, `recovered_blocks=0`, `recovery_attempts=0`, `recovery_successes=0`, `recovery_failures=0`, `unrecovered_blocks=0`, `telem_attempted=21`, `telem_delivered=21`, `telem_dropped=0`.
  - Found **1** raw positive-gross candidate at `poll=20` (`filtered_out=1`), and observed `best_spread_bps="+0.17"` (`CFG_0 AeroCL(1)->V3(100)`) at `poll=35`.
- **Economics:** `sim_total=0`, `sim_ok=0`, `paper_trades=0`. No candidate survived the permissive lower-bound cost floor (`100k gas * 0.001 gwei + INR 1.0` pre-tax equivalent) during the 3-minute HTTP polling window.
- **Measured Stage Latencies (`poll=20`, n=20):**
  - `cpu_route`: `n=20 p50=0.96 p90=1.17 p95=1.25 p99=1.26 max=1.26ms`
  - `cpu_prefilter`: `n=21 p50=0.00 p90=0.00 p95=0.00 p99=0.00 max=0.00ms`
  - `rpc_quote`: `n=20 p50=1154.76 p90=1333.09 p95=1366.21 p99=1387.24 max=1387.24ms`
  - `rate_sleep`: `n=20 p50=271.57 p90=274.21 p95=279.24 p99=280.42 max=280.42ms`
  - `sim`: `n=0 (UNAVAILABLE)`, `total_ws`: `n=0 (UNAVAILABLE)` (`ws=None`).


### Step 61: Phase 0.6 — 15-Minute Continuous WebSocket Shadow Validation (`0c5915e`, `DRY_RUN=true`, ₹0 Capital)
- **Block Cadence Verification:** Checked Base Mainnet blocks `72968344` (`ts=1797784044`) and `72969123` (`ts=1797784200`): `779` blocks in `156s` = **`0.2003 s/block` (~5 blocks/s)**, explaining the prior 779-block span.
- **15-Minute WS Shadow Run (`2026-12-20T16:35:19Z` to `16:50:39Z`, blocks `72970780..72975183`+):**
  - **WS Subscription & Block Delivery:** Connected to Alchemy Base WS (`newHeads` active, 0 disconnects). `ws_headers_rx=4539`, `realtime_blocks=137`, `recovered_blocks=203`, `unique_blocks_ok=319`, `scan_failures=0`, `gaps=69`, `unrecovered_blocks=755`, `dups=0`, `ooo=0`, `hdr_dropped=4337` (bounded `mpsc(64)` overflowed because `rpc_quote` + `rate_sleep` = `~942 ms/scan` vs `200 ms` block cadence).
  - **Detection & Economics:** `raw=16`, `filtered_out=16`, `stale=0`, `sim_total=0`, `sim_ok=0`, `sim_fail=0`, `paper_trades=0`. All 16 positive-gross candidates fell below the permissive lower-bound floor (`100k gas * 0.001 gwei + INR 1.0` pre-tax).
  - **Latencies (`16:50:39Z`):** `cpu_route` (`n=340 p50=1.06 p90=1.46 p95=1.59 p99=1.82 max=2.51ms`), `cpu_prefilter` (`n=356 p50=0.00 p99=0.01 max=0.01ms`), `rpc_quote` (`n=340 p50=671.88 p90=694.37 p95=715.61 p99=984.12 max=1236.43ms`), `rate_sleep` (`n=340 p50=269.88 p90=273.02 p95=273.98 p99=279.12 max=281.01ms`), `sig_q_wait/sim/total_ws = n=0 (UNAVAILABLE)`.
  - **Telemetry:** `telem_attempted=4762`, `telem_delivered=4762`, `telem_dropped=0`.


### Step 62: Phase 0.6.1 — Ingestion, Exact Block Scan Semantics, and Accounting Repair (`shared`, `monitor`, `bot`)
- **Explicit Scan Semantics (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`):** Added `ScanMode` (`ExactBlock` vs `LatestState`). WebSocket scans now pin `BlockId::number(ev.block_number)` (`ScanMode::ExactBlock`), while HTTP polling uses `ScanMode::LatestState`.
- **Header Coalescing & Reduced Work per Block (`crates/monitor/src/lib.rs`):** Added `coalesce_to_latest_header()` to drain stale queued headers to the newest header (emitting `HeadersCoalesced`), raised `MAX_CONCURRENT_MULTICALLS` to `8`, and removed the fixed 120ms multicall pacing sleep when using a keyed RPC (`!rpc_url.contains("mainnet.base.org")`).
- **Repaired Accounting (`bot/src/main.rs`):** Fixed `QUEUE_OVERFLOW_DROPPED` to increment `unrecovered_blocks` as well as `overflow_dropped_headers`, and separated `ws_headers_rx`, `ws_headers_enqueued`, `coalesced_skipped`, `exact_scans_ok`, `latest_scans_ok`, `unique_exact_blocks_ok`, `recovered_blocks`, `unrecovered_blocks`, and `permanently_skipped` without double-counting.
- **Verification:** `cargo test --workspace --locked --offline` (`27 passed, 0 failed`: 6 in `monitor`, 2 in `main.rs`, 15 in `mev_evidence.rs`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`40.29s`, exit code `0`). `DRY_RUN=true`, ₹0 deployed capital.


### Step 63: Phase 0.6.1.1 — Block-Identity Telemetry Accounting and Configurable RPC Pacing
- **Block-Identity Reconciliation (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  - Added `first_missing_block: u64` to `PipelineTelemetryEvent::BlockDeliveryIssue`, plus `RecoveryOutcome { block_number, succeeded }` and `RpcBatchResult { rpc_errors, rate_limit_429s, retries }`.
  - `QUEUE_OVERFLOW_DROPPED` no longer adds to `permanently_unrecovered_blocks` immediately; it records `overflow_dropped_headers` and `overflow_dropped_blocks`. Subsequent `BLOCK_GAP` and `RecoveryOutcome` reconcile by exact block number (`HashSet<u64>`), ensuring each permanently unrecovered block is counted at most once and any block present in `unique_exact_blocks_ok` or `recovery_succeeded_blocks` is excluded.
  - `HeadersCoalesced` is tracked separately as `coalesced_headers` and never added into `permanently_unrecovered_blocks`.
- **Configurable Multicall Pacing & Error Telemetry (`crates/shared/src/config.rs`, `crates/monitor/src/lib.rs`):**
  - Replaced the `cfg.rpc_url.contains("mainnet.base.org")` heuristic with explicit `MULTICALL_PACE_MS` (default `120`) and `MULTICALL_MAX_CONCURRENT` (default `4`).
  - Added bounded chunk retry (up to 2 retries with backoff) and `RpcBatchResult` telemetry recording `rpc_errors`, `rate_limit_429s`, and `retries`.
- **Verification:** `cargo test --workspace --locked --offline` (`31 passed, 0 failed`: 6 in `main.rs`, 15 in `mev_evidence.rs`, 6 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`30.00s`, exit code `0`). `DRY_RUN=true`, ₹0 deployed capital.


### Step 64: Phase 0.6.2 — Controlled 15-Minute Shadow Validation (`d1bdd64`, `DRY_RUN=true`, ₹0 Capital)
- **Configuration:** `DRY_RUN=true`, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`, `rpc=https://mainnet.base.org`, `ws=Alchemy Base WS`, `min_net_inr=1.0`, `pairs=10`, ₹0 deployed capital.
- **Run Window:** `2026-12-20T17:10:17Z` (WS subscribed) to `2026-12-20T17:25:15Z` (~15 minutes active WS streaming; blocks `72981207..72985669`, 4,462-block span).
- **Required Measurements (latest telemetry snapshot at `2026-12-20T17:24:52Z`):**
  - **Headers:** `ws_headers_rx=4374`, `ws_headers_enqueued=3224`, `overflow_dropped_headers=1150`, `overflow_dropped_blocks=1150`, `coalesced_headers=3109`, `dups=0`, `ooo=0`.
  - **Exact-Block Coverage & Recovery:** `unique_exact_blocks_ok=200` (`realtime_blocks=50`, `recovered_blocks=150`, `exact_scans_ok=200`, `latest_scans_ok=0`, `scan_failures=0`), `gaps=50`, `recovery_attempted_blocks=149`, `recovery_succeeded_blocks=149`, `recovery_failed_blocks=0`, `permanently_unrecovered_blocks=4077`.
  - **Provider Capacity:** `rpc_errors=0`, `rpc_429_errors=0`, `rpc_retries=0`.
  - **Latencies (`n=200`):** `cpu_route` (`p50=1.07 p95=1.56 p99=1.81 max=2.05ms`), `cpu_prefilter` (`n=204 p50=0.00 p95=0.00 p99=0.00 max=0.01ms`), `rpc_quote` (`p50=1164.15 p90=1319.36 p95=1403.61 p99=1551.03 max=2310.68ms`), `rate_sleep` (`p50=270.37 p90=272.65 p95=273.27 p99=276.15 max=289.01ms`), `sig_q_wait/sim/total_ws = n=0 (UNAVAILABLE)`.
  - **Candidates, Simulation & Stale Signals:** `raw=4`, `filtered_out=4`, `stale=0`, `sim_total=0`, `sim_ok=0`, `sim_fail=0`.
  - **Telemetry Channel:** `telem_attempted=1604`, `telem_delivered=1604`, `telem_dropped=0`.


### Step 65: Phase 0.6.3 — Asynchronous Recovery Worker, Leg 1 Deduplication, Pacing Decoupling, and Quote-Coverage Telemetry
- **Asynchronous Bounded Recovery (`crates/monitor/src/lib.rs`, `crates/shared/src/types.rs`, `bot/src/main.rs`):**
  - Moved `recover_missed_blocks_with` off the WebSocket ingestion loop into a dedicated bounded background worker (`RECOVERY_QUEUE_CAPACITY = 256`) with pending/scanned deduplication (`rec_pending`, `rec_scanned`) and `RecoveryBacklogUpdated` telemetry (`recovery_enqueued_blocks`, `recovery_queue_dropped`, `recovery_backlog`).
  - Preserved `ScanMode::ExactBlock` pinning (`BlockId::number(...)`) for both real-time and recovery scans.
- **Leg 1 Call Deduplication (`crates/monitor/src/lib.rs`):**
  - Added `deduplicate_leg1_calls` keyed by complete `(target: Address, call_data: Bytes)` call identity, preserving `route_to_leg1_idx` mapping from every original route to its deduplicated result.
- **Decoupled Request-Start Pacing & Concurrency (`crates/monitor/src/lib.rs`):**
  - Replaced post-RPC sleep under semaphore permit with `RequestStartPacer` (`sleep_until` outside `Semaphore`) so concurrency permits only bound in-flight RPC calls while request starts remain spaced by `>= MULTICALL_PACE_MS`.
- **Quote-Coverage, Wall-Time Profiling & Snapshot Ordering (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  - Added `leg1_calls_total`, `leg1_calls_ok`, `leg2_calls_total`, `leg2_calls_ok`, `usable_routes`, `prefiltered_candidates`, `semaphore_wait_us`, `leg1_batch_wall_us`, `leg2_batch_wall_us`, `total_scan_wall_us`, `rpc_request_count`, and `rpc_request_start_interval_us`.
  - Fixed telemetry snapshot ordering so recovery-triggered snapshots fire on `RecoveryOutcome` rather than mid-flight on `BlockScanned { is_recovery: true }`.
- **Verification:** `cargo test --workspace --locked --offline` (`35 passed, 0 failed`: 7 in `main.rs`, 15 in `mev_evidence.rs`, 9 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`33.59s`, exit code `0`). `DRY_RUN=true`, ₹0 deployed capital.


### Step 66: Phase 0.6.3.1 — Recovery Correctness, Queue-Drop Reconciliation, Global RPC Scheduling, and Signal Backpressure
- **Recovery Outcome Handling (`crates/monitor/src/lib.rs`):**
  - `recover_missed_blocks_with` now returns `Vec<(u64, bool)>`.
  - Added `RecoveryCoordinator` (`pending`, `in_flight`, bounded `scanned` `BTreeSet<u64>` capped at `MAX_SCANNED_RETAIN = 10_000`) so failed recoveries are never marked scanned, duplicate concurrent recovery attempts for the same block are prevented, and blocks scanned by real-time are skipped by recovery.
- **Recovery Queue-Drop Reconciliation & Backlog Visibility (`crates/shared/src/types.rs`, `bot/src/main.rs`):**
  - Updated `RecoveryBacklogUpdated` to report `queued`, `in_flight`, and `backlog_total` (`queued + in_flight`), plus `enqueued_block` / `dropped_block`.
  - `LatencyTelemetryAggregator` tracks `recovery_queue_dropped_blocks: HashSet<u64>` (distinct from `recovery_failed_blocks`), inserts dropped blocks into `permanently_unrecovered_blocks` unless already scanned/recovered, and removes them if subsequently recovered or exact-scanned.
- **Global RPC Scheduling (`crates/monitor/src/lib.rs`):**
  - Replaced per-batch `Semaphore` and `RequestStartPacer` with one shared `GlobalRpcScheduler` across real-time and recovery paths.
  - `acquire_rpc_slot()` acquires a `Semaphore` permit, checks the global pacer, and **drops the permit before sleeping** if the pacing interval has not elapsed; `last_actual_start` is recorded immediately before `aggregate3`, preventing post-semaphore bursts and measuring true global request-start intervals (including retries).
- **Signal Channel Backpressure (`crates/monitor/src/lib.rs`, `crates/shared/src/types.rs`, `bot/src/main.rs`):**
  - `scan_watchlist` measures `send_wait_us` and `send_failed` around `tx.send(signal).await` without discarding viable signals, reporting `sig_send_fail` and `sig_send_wait` in telemetry.
- **Verification:** `cargo test --workspace --locked --offline` (`37 passed, 0 failed`: 8 in `main.rs`, 15 in `mev_evidence.rs`, 10 in `monitor`, 3 in `shared`, 1 in `simulator`) and `cargo build --release --workspace --locked --offline` (`31.37s`, exit code `0`). `DRY_RUN=true`, ₹0 deployed capital.


### Step 67: Phase 0.6.4 — Controlled 15-Minute Shadow Validation (`0d9088d`, `DRY_RUN=true`, ₹0 Capital)
- **CI on `0d9088d`:** GitHub Actions run `50662349097` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50662349097`) completed with `conclusion=success`.
- **Configuration:** `DRY_RUN=true`, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`, `rpc=https://mainnet.base.org`, `ws=Alchemy Base WS`, `min_net_inr=1.0`, `pairs=10`, ₹0 deployed capital.
- **Run Window:** `2026-12-20T18:20:39Z` (WS subscribed) to `2026-12-20T18:35:27Z` (~14.8 minutes active WS streaming; latest block `73006713`).
- **Observed Telemetry (`18:35:27Z`):**
  - **Throughput & Coverage:** `unique_exact_blocks_ok=400` (~27.0 exact blocks/min vs ~13.7/min in Phase 0.6.2), `realtime_blocks=200` (vs 50), `recovered_blocks=200`, `exact_scans_ok=400`, `latest_scans_ok=0`, `scan_failures=0`.
  - **Queue Overflow & Coalescing:** `ws_headers_rx=4437`, `ws_headers_enqueued=4437`, `overflow_dropped_headers=0`, `overflow_dropped_blocks=0` (vs 1,150 in Phase 0.6.2), `coalesced_headers=4215`, `dups=0`, `ooo=0`.
  - **Recovery Backlog & Reconciliation:** `gaps=199`, `recovery_enqueued_blocks=456`, `recovery_queued=255`, `recovery_in_flight=1`, `recovery_backlog_total=256`, `recovery_completed=200`, `recovery_failed=0`, `recovery_queue_dropped=141`, `recovery_attempted_blocks=200`, `permanently_unrecovered_blocks=3759`.
  - **Global RPC Scheduling & Errors:** `rpc_req_count=6800`, `rpc_errors=0`, `rpc_429_errors=0`, `rpc_retries=0`, `req_interval` (`n=500 p50=127.05 p90=135.23 p95=167.46 p99=211.91 max=289.96ms`).
  - **Stage Latencies (`n=400`):** `cpu_route` (`p50=0.82ms`), `rpc_quote` (`p50=1033.71 p95=1299.62 p99=1400.98ms`), `leg1_wall` (`p50=1152.23ms`), `leg2_wall` (`p50=3035.42ms`), `scan_wall` (`p50=4318.81 p95=6225.47 p99=6861.68ms`), `rt_sem_wait` (`n=200 p50=5799.14 p95=11043.47ms`), `rec_sem_wait` (`n=200 p50=5704.98 p95=10027.14ms`).
  - **Quote Coverage:** `leg1_calls_total=132000`, `leg1_calls_ok=81196` (61.51%), `leg2_calls_total=383988`, `leg2_calls_ok=280788` (73.12%), `usable_routes=280788` (~702 usable routes/exact block).
  - **Candidates & Signal Queue:** `raw=42` (vs 4 in Phase 0.6.2), `prefiltered=0`, `filtered_out=42`, `stale=0`, `sim_total=0`, `sig_q_max=0`, `sig_backpressure=0`, `sig_send_fail=0`.


### Step 68: Phase 0.6.5 — Priority-Aware Scheduler, Leg 2 Pruning/Dedup, Candidate Rejection Breakdown & Shadow Run (`2359322`)
- **CI on `2359322`:** GitHub Actions run `50751102411` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50751102411`) completed with `conclusion=success`.
- **Implementation (`crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  - Added `RpcPriority::{Realtime, Recovery}` to `GlobalRpcScheduler` (`max_rec_concurrent = 1`, realtime-preemption via `rt_waiting` + `Notify` + RAII drop guards), preserving global concurrency (`4`) and global request-start pacing (`120ms`).
  - Filtered `Address::ZERO` V2 routers in `build_candidate_routes` and added `deduplicate_leg2_calls` by `(target, call_data)`.
  - Aggregated `SignalFilteredOut` breakdown (`filter_reasons`, `filter_by_symbol`, `filter_max_gross_wei`, `filter_floor_ratio_bps`) and logged `ws_rx_to_consume` and `consume_to_scan`.
  - **Tests:** `cargo test --workspace --locked --offline` (`41 passed, 0 failed`); `cargo build --release --workspace --locked --offline` (`43.91s`, exit code `0`).
- **Controlled 15-Minute Shadow Run (`2026-12-21T07:25:49Z` to `07:41:08Z`, `DRY_RUN=true`, ₹0 Capital, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`):**
  - **Realtime Priority Effect:** `realtime_blocks=263` (vs `200` in Phase 0.6.4, **+31.5%**), `recovered_blocks=97`, `exact_scans_ok=360`, `overflow_dropped_headers=0`, `scan_failures=0`. `rt_sem_wait p50=3170.51ms` (down from `5799.14ms`, **-45.3%**), `rec_sem_wait p50=33114.18ms`.
  - **Latency:** `ws_rx_to_consume p50=93.63ms`, `consume_to_scan p50=0.04ms`, `leg1_wall p50=994.04ms`, `leg2_wall p50=2354.32ms` (down from `3035.42ms`, **-22.4%**), `scan_wall p50=3323.52ms` (down from `4318.81ms`, **-23.1%**), `req_interval p50=127.60ms`.
  - **Resilience:** Handled a transient WS disconnect/reconnect at `07:37:02Z` (`rpc_errors=8`, `rpc_retries=8`, `rpc_429_errors=0`, `recovery_failed=0`).
  - **Candidate Rejection Breakdown:** `raw=8`, `prefiltered=0`, `filtered_out=8`, `filter_reasons={"BELOW_LOWER_BOUND_FLOOR": 8}`, `filter_by_symbol={"CFG_6": 8}`, `filter_max_gross_wei=647644184761` (~₹0.19 gross), `filter_floor_ratio_bps` (`p50=1092`, `max=1309` — at most 13.09% of the lower-bound cost floor).


### Step 69: Phase 0.6.6 — Scheduler Fairness, Leg 2 Dedup Measurement, Floor Audit & Structured Rejection Report (`0745fbf`)
- **CI on `0745fbf`:** GitHub Actions run `50754474109` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50754474109`) completed with `conclusion=success`.
- **Implementation (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  - Added per-priority RPC start counters (`rt_rpc_req`, `rec_rpc_req`), pre/post-dedup Leg 2 counters (`leg2_calls_raw`, `leg2_calls_total`, `leg2_dedup_saved`), bounded `filtered_samples` (`VecDeque<FilteredCandidateRecord>`, cap `50`), and scheduler contention/cancellation tests (`test_global_rpc_scheduler_sustained_realtime_and_bounded_recovery`, `test_global_rpc_scheduler_cancellation_safety`).
  - **Tests:** `cargo test --workspace --locked --offline` (`43 passed, 0 failed`); `cargo build --release --workspace --locked --offline` (`46.32s`, exit code `0`).
- **Candidate Floor Audit (`evaluate_cheap_prefilter` + `.env`):**
  - `base_token` = WETH (18 decimals); `LOAN_SIZES_WEI = 0.005, 0.01, 0.05 ETH`; `FLASH_LOAN_FEE_BPS=0` (Balancer V2); `POST_TAX_RETENTION=0.688` (31.2% VDA tax); `MIN_NET_PROFIT_INR=1.0`.
  - `l2_floor_wei = 100,000 * 0.001 gwei = 1e11 wei`; `min_net_floor_wei = (1.0 / 0.688) / 300,000 * 1e18 = 4.845e12 wei` -> `min_cost_floor_wei = 4,944,961,240,310 wei` (L1 data fee floor = `0` in prefilter). Using `.env` `ETH_INR_RATE=300,000.0` makes the prefilter ~2.4x more permissive than live Chainlink `~₹123k/ETH`.
- **Controlled 15-Minute Shadow Run (`2026-12-21T07:49:28Z` to `08:04:37Z`, `DRY_RUN=true`, ₹0 Capital, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`):**
  - **Scheduler Fairness & Backlog:** `realtime_blocks=274`, `recovered_blocks=106`, `exact_scans_ok=380`, `overflow_dropped_headers=0`, `scan_failures=0`. `rpc_req_count=6462` (`rt_rpc_req=4660` [72.1%], `rec_rpc_req=1802` [27.9%], `rpc_errors=2`, `rpc_retries=2`, `rpc_429_errors=0`). `rt_sem_wait p50=3017.60ms`, `rec_sem_wait p50=32926.18ms`. Recovery backlog stayed bounded (`recovery_queued=256`, `recovery_in_flight=1`, `recovery_backlog_total=257`, `recovery_completed=106`, `recovery_failed=0`, `recovery_queue_dropped=460`).
  - **Leg 2 Dedup Measurement:** `leg2_calls_raw=364,800`, `leg2_calls_total=364,800`, `leg2_dedup_saved=0` (proving Leg 2 `(target, call_data)` calls are unique per Leg 1 `mid_out`, and Phase 0.6.5's Leg 2 wall-time gain came from priority-aware scheduling).
  - **Structured Rejections:** `raw=28`, `prefiltered=0`, `filtered_out=28`, `filter_reasons={"BELOW_LOWER_BOUND_FLOOR": 28}`, `filter_by_symbol={"CFG_0": 28}`, `filter_max_gross_wei=735,042,753,885` (block `73248952`, `ratio_bps=1486` = 14.86% of `min_cost_floor_wei=4,944,961,240,310`, ~₹0.22 at 300k/ETH or ~₹0.09 at 123k/ETH).


### Step 70: Phase 0.6.7 — Economic Model Verification, On-Chain Balancer Fee Check, Scheduler Start Accounting & Historical Replay
- **Complete RPC Start Accounting (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  - Added `rt_rpc_starts` and `rec_rpc_starts` (`AtomicU64`) on `TelemetryCounters`, incremented directly inside `GlobalRpcScheduler::acquire_rpc_slot()` immediately before invoking `aggregate3` (capturing all actual starts, retries, and failed scans). Logged as `sched_rt_starts` and `sched_rec_starts`.
- **On-Chain Balancer Fee Verification (`bot/src/main.rs`):**
  - Added `verify_balancer_flash_loan_fee()` at startup reading `IVault.getProtocolFeesCollector()` and `IProtocolFeesCollector.getFlashLoanFeePercentage()` on Base Mainnet:
    - `balancer_vault=0xBA12222222228d8Ba445958a75a0704d566BF2C8`, `fee_collector=0xce88686553686DA562CE7Cea497CE749DA109f9F`, `fee_pct_1e18=0`, `onchain_flash_fee_bps=0` (matches `configured_flash_fee_bps=0`).
- **Cost-Model Boundary Tests & Phase 0.6.6 Candidate Replay (`crates/simulator/src/lib.rs`, `bot/src/main.rs`):**
  - Added `test_simulator_threshold_boundaries_and_phase_0_6_6_replay` (verifying `evaluate_inr_profitability` below/above `MIN_NET_PROFIT_INR=1.0` at both `₹300,000/ETH` and `₹123,000/ETH`, `dex_fees_inr == 0.0` when `dex_fees_included_in_quote=true`, and replaying all 8 distinct `gross_wei` values from the 28 Phase 0.6.6 `CFG_0` rejections — all rejected with negative net INR).
  - Added `test_prefilter_never_rejects_simulator_approved_under_same_rate` proving `evaluate_cheap_prefilter` never rejects any candidate approved by `evaluate_inr_profitability` under the same `eth_inr_rate`.
  - Added `test_recovery_accounting_reconciliation_after_retention_eviction` verifying `insert_bounded_cap` retention eviction and reconciliation.
- **Verification:** `cargo test --workspace --locked --offline` (`46 passed, 0 failed`: 11 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 3 in `shared`, 2 in `simulator`) and `cargo build --release --workspace --locked --offline` (`31.66s`, exit code `0`). `DRY_RUN=true`, ₹0 deployed capital.


### Step 71: Phase 0.6.8 — Fee Gate Hardening, Full Candidate Inputs, Prefilter Matrix & Shadow Run (`b74509c`)
- **CI on `b74509c`:** GitHub Actions run `50759638714` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50759638714`) completed with `conclusion=success`.
- **Implementation (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  - Hardened `verify_balancer_flash_loan_fee()` with Base Mainnet `chain_id == 8453` validation, full `U256` fixed-point comparison (`BALANCER_PCT_PER_BPS = 1e14`, no fractional-bps truncation), and fail-closed `Err(...)` when `!cfg.dry_run`.
  - Preserved `direction_label`, `loan_wei`, and `expected_final_wei` on `SignalFilteredOut` and `FilteredCandidateRecord`, and added `replay_candidate_through_cost_model()` (reporting gross INR, L2 gas INR, L1 fee INR, flash fee INR, tax INR, net INR, and missing data separately).
  - Expanded `test_prefilter_never_rejects_simulator_approved_under_same_rate` to a 1,280-case deterministic matrix (5 loan sizes × 4 ETH/INR rates × 4 gas/L1 assumptions × 4 flash-loan bps × 4 boundary deltas) and `test_recovery_accounting_reconciliation_after_retention_eviction` to exercise production `LatencyTelemetryAggregator::record()` under retention eviction.
  - **Tests:** `cargo test --workspace --locked --offline` (`48 passed, 0 failed`: 13 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 3 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`17.84s`, exit code `0`).
- **Controlled 15-Minute Shadow Run (`2026-12-21T08:24:10Z` to `08:38:55Z`, `DRY_RUN=true`, ₹0 Capital, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`):**
  - **Startup Fee Gate:** `chain_id=8453`, `fee_collector=0xce88686553686DA562CE7Cea497CE749DA109f9F`, `fee_pct_1e18=0`, `expected_fee_pct_1e18=0`, `configured_flash_fee_bps=0`.
  - **Scheduler-Admitted Starts vs Completed-Scan Totals:** `sched_rt_starts=3302` vs `rt_rpc_req=3301`; `sched_rec_starts=1133` vs `rec_rpc_req=1124` (`rpc_errors=5`, `rpc_retries=5`, `rpc_429_errors=0`).
  - **Coverage & Backlog:** `exact_scans_ok=260` (`realtime_blocks=194`, `recovered_blocks=66`), `overflow_dropped_headers=157`, `coalesced_headers=3665`, `recovery_queued=256`, `recovery_in_flight=1`, `recovery_backlog_total=257`, `recovery_completed=66`, `recovery_failed=0`, `recovery_queue_dropped=256`, `permanently_unrecovered_blocks=3618`.
  - **Candidates:** `raw=9`, **`prefiltered=1`**, `filtered_out=8`, **`stale=1`** (`sig_send_wait=0.01ms`; dropped by simulator as stale due to `scan_wall p50=3867.00ms` vs `MAX_SIGNAL_AGE_BLOCKS=2`). All 8 rejected candidates preserved full inputs (`CFG_0`: 7, `CFG_6`: 1; max `gross_wei=994,661,391,427` at block `73258544`, `ratio_bps=2011` = 20.11% of floor).


### Step 72: Phase 0.6.9 — Fresh-State Revalidation, Operational `candidate_replay`, Lifetime Recovery Ledger & Shadow Run (`1872662`)
- **CI on `1872662`:** GitHub Actions run `50764223834` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50764223834`) completed with `conclusion=success`.
- **Implementation (`crates/shared/src/types.rs`, `crates/simulator/src/lib.rs`, `bot/src/main.rs`, `bot/src/bin/candidate_replay.rs`):**
  - Added `SignalRevalidated` and `SignalRevalidationRejected` telemetry and fresh-state 2-hop route revalidation (`quote_leg_at_block` at `fresh_block = latest_blk`) in `run_simulator` without relaxing `MAX_SIGNAL_AGE_BLOCKS=2`.
  - Built operational `candidate_replay` CLI (`bot/src/bin/candidate_replay.rs`, supporting UTF-8 & UTF-16LE logs) querying block-specific `baseFeePerGas`, `GasPriceOracle.getL1Fee()` at `BlockId::number(block)`, and Chainlink ETH/USD * `USD_INR_RATE`, keeping missing fields as `UNKNOWN` / `Incomplete`.
  - Added lifetime recovery counters (`recovery_queue_dropped_lifetime`, `recovery_completed_lifetime`, `recovery_failed_lifetime`, `recovery_enqueued_lifetime`) alongside retained-window sets.
  - **Tests:** `cargo test --workspace --locked --offline` (`49 passed, 0 failed`); `cargo build --release --workspace --locked --offline` (`38.67s`, exit code `0`).
- **Operational `candidate_replay` on Phase 0.6.8 (`8` candidates):** `8/8` `completeness=Complete`, all `net < 0` (`INR -0.1360` to `INR -0.2222`).
- **Controlled 15-Minute Shadow Run (`2026-12-21T08:53:16Z` to `09:08:24Z`, `DRY_RUN=true`, ₹0 Capital, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`):**
  - **Fresh-State Revalidation:** `raw=30`, `prefiltered=2`, `filtered_out=28`, `stale=0`, `revalidated=0`, `reval_rejected=2`, `reval_reject_reasons={"OPPORTUNITY_DISAPPEARED": 2}`, `reval p50=550.45ms max=785.95ms`, `sim_total=0`. Both prefilter-passing candidates were revalidated against fresh state and rejected because the arbitrage had already closed.
  - **Scheduler & Coverage:** `exact_scans_ok=360` (`realtime_blocks=265`, `recovered_blocks=95`), `overflow_dropped_headers=0`, `sched_rt_starts=4508` vs `rt_rpc_req=4507`, `sched_rec_starts=1615` vs `rec_rpc_req=1615` (`rpc_errors=2`, `rpc_retries=2`, `rpc_429_errors=0`).
  - **Recovery Ledger:** `recovery_enqueued_lifetime=351`, `recovery_completed_lifetime=95`, `recovery_failed_lifetime=0`, `recovery_queue_dropped_lifetime=444`, `permanently_unrecovered_retained=3756`.
  - **Operational `candidate_replay` on Phase 0.6.9 (`28` unique rejected candidates):** `28/28` `completeness=Complete`; `25/28` `net < 0`, `3/28` slightly positive (`INR +0.2066` at block `73265951` `CFG_6`, `INR +0.0295` at block `73264652` `CFG_0`, `INR +0.0008` at block `73266903` `CFG_2`) — all below `MIN_NET_PROFIT_INR=1.0`.


### Step 73: Phase 0.6.10 — Historical Replay Accuracy, Calldata Reconstruction, Durable Recovery Ledger & Shadow Run (`39f2ec9`)
- **CI on `39f2ec9`:** GitHub Actions run `50768531210` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50768531210`) completed with `conclusion=success` (Foundry Test Suite: 23s, Rust Test Suite: 1m8s).
- **Implementation (`crates/shared/src/types.rs`, `crates/shared/src/ledger.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`, `bot/src/bin/candidate_replay.rs`):**
  - Added `InputProvenance` (`HistoricallyObserved`, `HistoricallyReconstructed`, `Estimated`, `Unknown`) and `ReplayCompleteness` (`HistoricallyComplete`, `Estimated`, `Incomplete`) so `candidate_replay` never marks a row `HistoricallyComplete` when any material cost input is estimated or unknown.
  - Preserved full route/token inputs (`base_token`, `quote_token`, `leg1`, `leg2`) on `SignalFilteredOut` / `FilteredCandidateRecord` (`FILTERED_CANDIDATE_JSON=...`) and reconstructed exact ABI-encoded `executeArbitrageMulti` calldata (452 bytes) in `candidate_replay`, computing L1 fees via `GasPriceOracle.getL1Fee(reconstructed_calldata)` at `BlockId::number(cand.block_number)`.
  - Pinned Chainlink ETH/USD (`decimals()`, `latestRoundData()` with `roundId`/`answer`/`updatedAt` and `<= 3600s` staleness check against `block.timestamp`), Balancer `getProtocolFeesCollector()` + `getFlashLoanFeePercentage()`, and `eth_getBlockByNumber` `baseFeePerGas` to `BlockId::number(cand.block_number)` without current-state or config fallbacks; labeled unbroadcast L2 gas (`350,000`) as `Estimated` and priority fee as `Unknown`.
  - Added SQLite-backed `DurableRecoveryLedger` (`recovery_blocks` table) in `crates/shared/src/ledger.rs` and wired it into `bot/src/main.rs` (`durable_rec_discovered`, `durable_rec_enqueued`, `durable_rec_dropped`, `durable_rec_recovered`, `durable_rec_failed`, `durable_perm_unrecovered`).
  - **Tests:** `cargo test --workspace --locked --offline` (`53 passed, 0 failed`: 4 in `candidate_replay.rs`, 13 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 4 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`22.23s`, exit code `0`).
- **Controlled 15-Minute Shadow Run (`2026-12-21T09:20:51Z` to `09:35:45Z`, `DRY_RUN=true`, ₹0 Capital, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`, `MAX_SIGNAL_AGE_BLOCKS=2`):**
  - **Coverage & Durable Recovery:** `ws_headers_rx=4318`, `ws_headers_enqueued=4318`, `overflow_dropped_headers=0`, `coalesced_headers=4039`, `exact_scans_ok=360` (`realtime_blocks=263`, `recovered_blocks=97`, `latest_scans_ok=0`, `scan_failures=0`). Durable SQLite recovery matched in-memory retention: `durable_rec_discovered=4039`, `durable_rec_enqueued=353`, `durable_rec_dropped=433`, `durable_rec_recovered=97`, `durable_rec_failed=0`, `durable_perm_unrecovered=3686`.
  - **Scheduler & Latency:** `sched_rt_starts=4473` vs `rt_rpc_req=4472`, `sched_rec_starts=1653` vs `rec_rpc_req=1649` (`rpc_errors=1`, `rpc_retries=1`, `rpc_429_errors=0`); `cpu_route p50=1.41ms`, `rpc_quote p50=1069.82ms`, `scan_wall p50=3359.63ms`.
  - **Candidates & `candidate_replay`:** `raw=2`, `prefiltered=0`, `filtered_out=2` (`BELOW_LOWER_BOUND_FLOOR`, `CFG_0` at blocks `73274947` and `73274965`). `candidate_replay.exe` reported `REPLAY_SUMMARY total=2 historically_complete=0 estimated=2 incomplete=0`:
    - Block `73274947` (`CFG_0`, `Aero->V3`): `calldata_len=Some(452)` (`HistoricallyReconstructed`), `gross=INR 0.0178`, `flash_fee=INR 0.0000` (`HistoricallyObserved`), `l2_gas=INR 0.2227` (`Estimated, priority=Unknown`), `l1_fee=INR 0.0003` (`HistoricallyReconstructed`), `eth_inr=Some(127252.12372675)` (`HistoricallyObserved`), `tax=INR 0.0055`, `net=INR -0.2107`, `completeness=Estimated missing=["priority_fee"]`.
    - Block `73274965` (`CFG_0`, `Aero->V3`): `calldata_len=Some(452)` (`HistoricallyReconstructed`), `gross=INR 0.0429`, `flash_fee=INR 0.0000` (`HistoricallyObserved`), `l2_gas=INR 0.2227` (`Estimated, priority=Unknown`), `l1_fee=INR 0.0003` (`HistoricallyReconstructed`), `eth_inr=Some(127252.12372675)` (`HistoricallyObserved`), `tax=INR 0.0134`, `net=INR -0.1934`, `completeness=Estimated missing=["priority_fee"]`.


### Step 74: Phase 0.6.11 — Exact Calldata, Recovery Ledger Integrity & Replay Audit (`1380049`)
- **CI on `1380049`:** GitHub Actions run `50773376290` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50773376290`) completed with `conclusion=success` (Rust Test Suite: 1m10s, Foundry Test Suite: 26s).
- **Implementation (`crates/shared/src/calldata.rs`, `crates/shared/src/ledger.rs`, `crates/simulator/src/lib.rs`, `crates/executor/src/lib.rs`, `bot/src/main.rs`, `bot/src/bin/candidate_replay.rs`):**
  - Consolidated `IFlashArbExecutor` ABI, `try_to_sol_leg` (rejecting out-of-range `int24` instead of `unwrap_or_default()`), `compute_min_onchain_profit`, `compute_min_onchain_profit_from_pct`, and `encode_execute_arbitrage_multi` in `crates/shared/src/calldata.rs`. Updated `simulator`, `executor`, and `candidate_replay` to use this single canonical path and reconstruct `_minOnChainProfit` deterministically before querying `GasPriceOracle.getL1Fee(...)`.
  - Separated `ETH/USD` (`HistoricallyObserved`, logging `round_id`, `answer`, `decimals`, `updated_at`, `block_ts`), `USD/INR` (`ConfiguredAssumption`), and `ETH/INR` (`PartiallyHistorical`), plus explicit `estimate_notes` (`l2_gas=350k_static_estimate`, `priority_fee=unknown_omitted_0_optimistic`, `usd_inr=configured_assumption`).
  - Upgraded `DurableRecoveryLedger` to an all-observed-blocks lifecycle ledger (`recovery_blocks` with safe `ALTER TABLE` migration), recording realtime-only `mark_exact_scanned` inserts, separating unique-block state totals from transition/event counters (`enqueue_events`, `drop_events`, `recovery_events`, `failure_events`, `exact_scan_events`), and surfacing SQLite errors via `durable_write_errors` in `bot/src/main.rs`.
  - **Tests:** `cargo test --workspace --locked --offline` (`54 passed, 0 failed`: 4 in `candidate_replay.rs` including byte-for-byte production builder comparison & invalid `int24` rejection, 13 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 5 in `shared` including realtime-only blocks & `PRAGMA query_only` write-error surfacing, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`8.06s`, exit code `0`, zero warnings in project crates).
- **Controlled 15-Minute Shadow Run (`2026-12-21T09:48:40Z` to `10:03:51Z`, `DRY_RUN=true`, ₹0 Capital, `MULTICALL_PACE_MS=120`, `MULTICALL_MAX_CONCURRENT=4`, `MAX_SIGNAL_AGE_BLOCKS=2`):**
  - **Coverage & All-Observed-Blocks Durable Ledger:** `ws_headers_rx=4376`, `ws_headers_enqueued=4376`, `overflow_dropped_headers=0`, `coalesced_headers=4096`, `exact_scans_ok=360` (`realtime_blocks=265`, `recovered_blocks=95`, `latest_scans_ok=0`, `scan_failures=0`). Durable SQLite summary (cumulative across restarts): `durable_observed_blocks=8569`, `durable_rt_scanned_blocks=360`, `durable_rec_discovered=8304`, `durable_rec_enqueued=709`, `durable_rec_dropped=902`, `durable_rec_recovered=196`, `durable_rec_failed=0`, `durable_perm_unrecovered=7595`; transition/event counters: `durable_enqueue_events=352`, `durable_drop_events=440`, `durable_recovery_events=95`, `durable_failure_events=0`, `durable_exact_scan_events=360`, `durable_write_errors=0`.
  - **Scheduler & Latency:** `sched_rt_starts=4506` vs `rt_rpc_req=4505`, `sched_rec_starts=1629` vs `rec_rpc_req=1615` (`rpc_errors=0`, `rpc_429_errors=0`, `rpc_retries=0`); `cpu_route p50=1.40ms`, `rpc_quote p50=1122.84ms`, `scan_wall p50=3388.61ms`.
  - **Candidates & `candidate_replay` (`REPLAY_SUMMARY total=14 historically_complete=0 estimated=14 incomplete=0`):**
    - `raw=14`, `prefiltered=0`, `filtered_out=14` (`BELOW_LOWER_BOUND_FLOOR`, `CFG_0`, max `gross_wei=718,610,186,460`).
    - All `14/14` replayed candidates reconstructed exact 452-byte calldata (`nonzero_bytes` 82–101, `HistoricallyReconstructed`), `l1_fee` (`INR 0.0002`–`0.0004`, `HistoricallyReconstructed`), `flash_fee=INR 0.0000` (`HistoricallyObserved`), `eth_usd` (`1495.16`–`1497.42`, `HistoricallyObserved`), `usd_inr=85.00` (`ConfiguredAssumption`), `eth_inr` (`127088.60`–`127280.82`, `PartiallyHistorical`), and `l2_gas` (`INR 0.2224`–`0.2228`, `Estimated, priority=Unknown`).
    - All `14/14` were classified `completeness=Estimated` (`missing=["priority_fee"]`, `estimate_notes=["l2_gas=350k_static_estimate", "priority_fee=unknown_omitted_0_optimistic", "usd_inr=configured_assumption"]`) with negative estimated net (`INR -0.1598` to `INR -0.2158`).


### Step 75: Phase 0.6.12 — Profit Guard Reconciliation, `int24` Bounds & Telemetry Shutdown Drain (`39362ee`)
- **CI on `39362ee`:** GitHub Actions run `50779590662` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50779590662`) completed with `conclusion=success` (Rust Test Suite: 56s, Foundry Test Suite: 23s).
- **Implementation (`crates/shared/src/calldata.rs`, `contracts/test/FlashArbExecutor.t.sol`, `bot/src/main.rs`):**
  - Reconciled Rust and Solidity `_minOnChainProfit` semantics: `FlashArbExecutor.sol` computes `amountOwed = amount + fee` before checking `assetReceived >= amountOwed + arb.minOnChainProfit`, so `compute_min_onchain_profit` and `compute_min_onchain_profit_from_pct` in `crates/shared/src/calldata.rs` now compute strictly the post-flash-fee minimum on-chain profit in wei without double-counting `flash_fee_wei`.
  - Added explicit `(-8_388_608..=8_388_607)` `int24` bounds validation in `try_to_sol_leg` (since `alloy::primitives::aliases::I24::try_from` accepted `-8_388_609`).
  - Added `test_NonZeroFlashFee_MinOnChainProfitNotDoubleCounted` to `contracts/test/FlashArbExecutor.t.sol` verifying non-zero Balancer flash-loan fee (`feeBps = 5`) against `amount + fee + minOnChainProfit`.
  - Added final queue-drain flush and `DurableRecoveryLedger` summary logging on telemetry worker shutdown in `bot/src/main.rs`, plus `test_telemetry_shutdown_drains_queue_and_flushes_durable_ledger`.
- **Verification:** `cargo test --workspace --locked --offline` (`57 passed, 0 failed`: 4 in `candidate_replay.rs`, 14 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 7 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`42.52s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, ₹0 deployed capital, no live broadcasting.


### Step 76: Phase 0.6.13 — End-to-End Accounting Invariants (`660e606`)
- **CI on `660e606`:** GitHub Actions run `50783871940` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50783871940`) completed with `conclusion=success` (Rust Test Suite: 50s, Foundry Test Suite: 24s).
- **Implementation (`crates/shared/src/tax.rs`, `crates/executor/src/lib.rs`, `bot/src/bin/candidate_replay.rs`):**
  - Added canonical `evaluate_inr_profitability_exact_fee_wei` and `reconstruct_pre_fee_output_wei` in `crates/shared/src/tax.rs` (with fail-closed guard on non-finite/non-positive `eth_inr_rate`).
  - Fixed double-counting of `flash_loan_fee` in `crates/executor/src/lib.rs` when decoding Solidity's `ArbitrageExecuted` event (`netProfit` is already post-`feePaid`; executor now reconstructs pre-fee `final_amount_wei = loan + feePaid + netProfit` and passes exact `feePaid` into `evaluate_inr_profitability_exact_fee_wei`, ensuring fees are counted once and `tax_liability_inr` / `gross_gain_inr` are computed on pre-fee gross).
  - Updated `bot/src/bin/candidate_replay.rs` to call `evaluate_inr_profitability_exact_fee_wei` directly with exact historical `flash_fee_wei`.
  - Added `test_accounting_invariants_single_fee_count_and_executor_replay_parity` (proving simulator, Solidity/executor, and replay produce identical `InrTaxEvaluation`) and `test_accounting_edge_cases_rounding_and_tax_separation` (negative gross -> zero tax, NaN rate -> fail-closed zero, exact sum invariant).
- **Verification:** `cargo test --workspace --locked --offline` (`59 passed, 0 failed`: 4 in `candidate_replay.rs`, 14 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 9 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`42.00s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, ₹0 deployed capital, no live broadcasting.


### Step 77: Phase 0.6.14 — Durable State and Recovery (`a4b306c`)
- **CI on `a4b306c`:** GitHub Actions run `50792987050` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50792987050`) completed with `conclusion=success` (Rust Test Suite: 1m20s, Foundry Test Suite: 25s).
- **Implementation (`crates/shared/src/ledger.rs`, `bot/src/main.rs`):**
  - Added `recovery_sessions` table (`ACTIVE`, `CLEAN_SHUTDOWN`, `UNCLEAN_INTERRUPTED`) and `start_session` / `finish_session_clean` / `unclean_session_count` on `DurableRecoveryLedger` so interrupted/crashed sessions are explicitly detected and classified on startup.
  - Added `recovery_events` table (`event_key TEXT UNIQUE`) and `record_idempotent_transition` for idempotent event history without duplicate inflation.
  - Added `reconcile_in_memory` (`DurableReconciliationReport`) to verify durable vs in-memory block and unrecovered counts.
  - Wired `start_session` (logging `warn!` if `prior_unclean_sessions > 0`) and `finish_session_clean` into `bot/src/main.rs`.
  - Added tests `test_durable_recovery_legacy_schema_migration_and_idempotency`, `test_durable_recovery_interrupted_shutdown_classification`, and `test_durable_recovery_idempotent_events_and_reconciliation`.
- **Verification:** `cargo test --workspace --locked --offline` (`62 passed, 0 failed`: 4 in `candidate_replay.rs`, 14 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 12 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`41.81s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, ₹0 deployed capital, no live broadcasting.


### Step 78: Phase 0.6.14.1 — Atomic Event Persistence and Production Reconciliation (`767b0e4`)
- **CI on `767b0e4`:** GitHub Actions run `50803558494` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50803558494`) completed with `conclusion=success` (Foundry Test Suite: 29s, Rust Test Suite: 1m23s).
- **Implementation (`crates/shared/src/ledger.rs`, `bot/src/main.rs`):**
  - **Atomic SQLite transactions:** `record_idempotent_transition_for_chain` validates the transition name upfront (returning `Err(...)` for unsupported transitions before any DB write), then wraps `INSERT OR IGNORE INTO recovery_events` and `apply_transition_on_conn` (`recovery_blocks` update) in a single `unchecked_transaction()`. Any `recovery_blocks` error rolls back the `recovery_events` insert, and `tx.commit()` errors are surfaced.
  - **Canonical event identity & migration:** Added `chain_id` and `UNIQUE(chain_id, session_id, event_key)` on `recovery_events` (with transactional migration from Phase 0.6.14's `recovery_events` table), plus deterministic `canonical_event_key(chain_id, block_number, transition, context)` requiring zero resetting in-memory counters.
  - **Production telemetry integration:** Extracted `persist_telemetry_event_durably` in `bot/src/main.rs` and routed all 6 production lifecycle paths (`EXACT_SCANNED`, `GAP_UNRECOVERED`, `FAILED`, `RECOVERED`, `ENQUEUED`, `DROPPED`) through `record_idempotent_transition_for_chain`.
  - **Two-way session-scoped reconciliation:** `session_unique_summary(session_id)` (`COUNT(DISTINCT block_number)` per transition) and `reconcile_in_memory(...)` compare per-session durable unique-block counts against `LatencyTelemetryAggregator` unique-block sets in both directions (`durable < in_memory` and `durable > in_memory`), flagging `None` counters as unavailable rather than `0`, and running at clean shutdown without overwriting durable data.
- **Verification:** `cargo test --workspace --locked --offline` (`63 passed, 0 failed`: 4 in `candidate_replay.rs`, 14 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 13 in `shared` including `test_durable_recovery_atomic_rollback_on_state_update_failure` via SQLite trigger injection, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`35.23s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, ₹0 deployed capital, no live broadcasting.


### Step 79: Phase 0.6.14.2 — Reconciliation Counter Correctness and Chain-State Isolation (`f47240a`)
- **CI on `f47240a`:** GitHub Actions run `50805679080` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50805679080`) completed with `conclusion=success` (Foundry Test Suite: 25s, Rust Test Suite: 1m23s).
- **Implementation (`crates/shared/src/ledger.rs`, `bot/src/main.rs`):**
  - **Lifetime session-unique reconciliation:** Added `unique_recovery_enqueued_total`, `unique_recovery_completed_total`, and `unique_recovery_failed_total` to `LatencyTelemetryAggregator` in `bot/src/main.rs` so shutdown reconciliation compares lifetime session-unique totals (alongside `unique_exact_blocks_ok_total`) against `session_unique_summary(chain_id, session_id)` rather than retention-capped `BTreeSet::len()` values.
  - **Genuine multi-chain `recovery_blocks` (Option B):** Updated `recovery_blocks` primary identity to `PRIMARY KEY (chain_id, block_number)` with transactional migration of legacy single-chain tables to `chain_id = 8453`, chain-scoped `apply_transition_on_conn`, `summary_for_chain`, `session_unique_summary(chain_id, session_id)`, and `reconcile_in_memory(chain_id, session_id, ...)`.
  - **Realtime vs recovery scan semantics:** Separated `RECOVERY_EXACT_SCANNED` (`recovery_scanned = 1`, `recovery_scan_events += 1`, does not set `realtime_scanned` and does not clear `failed`) from realtime `EXACT_SCANNED` (`realtime_scanned = 1`, `exact_scan_events += 1`, clears `failed`).
  - **Integer boundary validation:** Added `to_sqlite_i64` rejecting `chain_id` or `block_number` exceeding `i64::MAX` before any SQLite write.
- **Verification:** `cargo test --workspace --locked --offline` (`65 passed, 0 failed`: 4 in `candidate_replay.rs`, 15 in `main.rs` including `test_reconciliation_after_retention_eviction`, 15 in `mev_evidence.rs`, 15 in `monitor`, 14 in `shared` including `test_durable_recovery_scan_semantics_and_i64_bounds` and multi-chain isolation assertions, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`34.52s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, ₹0 deployed capital, no live broadcasting.


### Step 80: Phase 0.6.14.3 — Authoritative Unique-Block Reconciliation (`beed872`)
- **CI on `beed872`:** GitHub Actions run `50806694663` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50806694663`) completed with `conclusion=success` (Foundry Test Suite: 20s, Rust Test Suite: 1m12s).
- **Implementation (`bot/src/main.rs`):**
  - Added authoritative chain-scoped session-lifetime deduplication sets (`session_exact_scanned`, `session_enqueued`, `session_recovered`, `session_failed` as `BTreeSet<(u64, u64)>`) inside `LatencyTelemetryAggregator`, completely decoupled from bounded diagnostic retention sets (`insert_bounded_cap`), and added `record_for_chain` + `session_unique_counts(chain_id)`.
  - Aligned `session_failed` semantics identically with durable `session_unique_summary` (`COUNT(DISTINCT block_number)` with a `FAILED` event, regardless of prior or subsequent recovery/realtime scans).
  - Extended `test_reconciliation_after_retention_eviction` to re-submit evicted block `100` under both same (`realtime_scan`) and different (`recovery_scan`) contexts and confirm exact reconciliation; added `test_failed_block_semantics_and_multichain_aggregator_isolation` covering all 5 failed-block edge cases and Base (`8453`) vs Arbitrum (`42161`) isolation.
- **Verification:** `cargo test --workspace --locked --offline` (`66 passed, 0 failed`: 4 in `candidate_replay.rs`, 16 in `main.rs`, 15 in `mev_evidence.rs`, 15 in `monitor`, 14 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`17.62s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, ₹0 deployed capital, no live broadcasting.


### Step 81: Phase 0.6.15 — Security and Configuration Foundation (`e17d322`)
- **CI on `e17d322`:** GitHub Actions run `50808478004` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50808478004`) completed with `conclusion=success` (Foundry Test Suite: 25s, Rust Test Suite: 1m20s).
- **Security Findings & Remediations (`crates/shared/src/config.rs`, `crates/executor/src/lib.rs`, `bot/src/main.rs`):**
  1. **Broadcast Prohibition:** Added `research_mode` (`RESEARCH_MODE`, defaulting `true` in `DRY_RUN=true`) and `ensure_broadcast_allowed(&cfg)` in `crates/executor/src/lib.rs`. In `dry_run || research_mode`, `run_executor` never parses `private_key` or constructs a wallet-backed provider; `SystemConfig::validate()` fails closed if `research_mode && !dry_run`.
  2. **Secret Hygiene & Log Redaction:** Replaced derived `#[derive(Debug)]` on `SystemConfig` with custom `fmt::Debug` that outputs `[REDACTED]` for `private_key` and redacts API keys/userinfo in `rpc_url`/`ws_url` via `redact_url_credentials()`. Applied `redact_url_credentials` to startup logs in `bot/src/main.rs`. Confirmed via `git ls-files` that `.env` and key files are not tracked (only `.env.example`).
  3. **Configuration Validation & Safe Defaults:** Added `SystemConfig::validate()` enforcing `http://`/`https://` for `RPC_URL`, `ws://`/`wss://` for `WS_URL`, valid EVM `Address`es for all contracts/routers/tokens, finite positive `ETH_INR_RATE`/`USD_INR_RATE`/`MAX_GAS_GWEI`, `PRIOR_WIN_RATE` in `(0.0, 1.0]`, `FLASH_LOAN_FEE_BPS <= 10_000`, `MAX_SIGNAL_AGE_BLOCKS >= 1`, `MAX_DAILY_REVERTS >= 1`, and non-zero `CONTRACT_ADDRESS` + non-Anvil key when `!dry_run`.
  4. **Contract & Dependency Audit:** Verified `FlashArbExecutor.sol` (`onlyOwner`, `approvedRouters` allowlist, `_activeLoanHash` reentrancy/initiator lock, `forceApprove(..., 0)` reset, balance-delta accounting, `SafeERC20`, `withdraw` restricted to `owner`) and pinned lockfiles (`Cargo.lock`, `package-lock.json`).
  5. **Review Qualification Cleanup:** Removed unmeasured `~700 KB` memory estimate comment in `bot/src/main.rs`.
- **Verification:** `cargo test --workspace --locked --offline` (`69 passed, 0 failed`: 4 in `candidate_replay.rs`, 16 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 15 in `monitor`, 16 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`35.16s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, ₹0 deployed capital, no live broadcasting.


### Step 82: Phase 0.6.15.1 — Fail-Closed Configuration Parsing (`a0c2626`)
- **CI on `a0c2626`:** GitHub Actions run `50809767509` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50809767509`) completed with `conclusion=success` (Foundry Test Suite: 28s, Rust Test Suite: 1m8s).
- **Fixes (`crates/shared/src/config.rs`):**
  - **Strict boolean parsing:** Added `parse_strict_bool` accepting only `"true"`/`"false"` (case-insensitive after trimming) and rejecting empty strings, typos (`"treu"`), `"1"`, `"0"`, `"yes"`, etc. Applied to `DRY_RUN`, `RESEARCH_MODE`, and `ENABLE_FACTORY_SCAN`.
  - **Strict loan-size parsing:** Added `parse_loan_sizes_wei` rejecting empty strings, empty entries (`"100,,200"`), invalid `u128` entries (reporting the offending entry index), and zero values instead of `filter_map` silent drops.
  - **Complete numeric validation:** Validated `DEX_FEE_BPS <= 10_000`, `POLL_INTERVAL_MS >= 1`, `MULTICALL_MAX_CONCURRENT >= 1` (rejecting `0` rather than silently coercing), `SCALE_OUT_TARGET_INR > 0` & finite, and explicitly documented `MULTICALL_PACE_MS == 0` as permitted for uncapped local/dedicated RPCs.
  - **Regression tests:** Added `test_strict_boolean_parsing_and_loan_sizes` and `test_from_env_fail_closed_on_malformed_booleans_and_loan_sizes` (via deterministic `from_env_with_lookup`).
- **Verification:** `cargo test --workspace --locked --offline` (`71 passed, 0 failed`: 4 in `candidate_replay.rs`, 16 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 15 in `monitor`, 18 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`34.82s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 83: Phase 0.7.0 — Data Completeness Framework & Strict `TARGET_TOKENS` (`ccc7a78`)
- **CI on `ccc7a78`:** GitHub Actions run `50811069337` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50811069337`) completed with `conclusion=success` (Rust Test Suite: 1m19s, Foundry Test Suite: 23s).
- **Implementation (`crates/shared/src/completeness.rs`, `crates/shared/src/lib.rs`, `crates/shared/src/config.rs`, `bot/src/main.rs`):**
  - **Strict `TARGET_TOKENS` cleanup:** Added `parse_target_tokens` in `crates/shared/src/config.rs` rejecting empty strings and empty entries (`"tokenA,,tokenB"`) with the offending entry index.
  - **Coverage & missing/delayed/unrecovered tracking:** Added `BlockCoverageMetrics::from_observed_sets` computing `expected_blocks`, `observed_blocks`, `missing_blocks`, `delayed_blocks`, `unrecovered_blocks`, and `coverage_ratio()`.
  - **Failure taxonomy:** Added `DataFailureKind` (`ArchiveUnavailable`, `StatePruned`, `RateLimited`, `TransportError`, `ProviderUnsupported`, `UnknownRpcError`), `classify_data_failure`, and `FailureBreakdown`.
  - **Provenance, confidence & fail-closed reports:** Added `DataProvenance`, `DataConfidence` (`HIGH`/`MEDIUM`/`LOW`/`UNUSABLE`), `CompletenessStatus` (`COMPLETE`/`PARTIAL`/`INCOMPLETE`), and `ChainCompletenessReport` (never `COMPLETE` when any block is missing/unrecovered or any failure occurred). Wired `ChainCompletenessReport::summary_line()` into `bot/src/main.rs` clean shutdown logging.
  - **Durable checkpoints & resumable collection:** Added SQLite `DataCompletenessStore` (`acquisition_checkpoints` with `next_resume_block` & `record_checkpoint_progress`, plus `completeness_reports`).
- **Verification:** `cargo test --workspace --locked --offline` (`74 passed, 0 failed`: 4 in `candidate_replay.rs`, 16 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 15 in `monitor`, 21 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`35.69s`, exit code `0`, zero warnings in project crates); Foundry CI passed (`7/7` tests). `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 84: Phase 0.7.0.1 — Production Completeness and Checkpoint Integrity (`fdca007`)
- **CI on `fdca007`:** GitHub Actions run `50812745059` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50812745059`) completed with `conclusion=success` (Rust Test Suite: 1m31s, Foundry Test Suite: 23s).
- **Fixes & Production Integration (`crates/shared/src/completeness.rs`, `bot/src/main.rs`):**
  1. **Checkpoint DB/parse error propagation:** Updated `DataCompletenessStore::next_resume_block` to use `OptionalExtension`, returning `Ok(Some(range_start))` only on `QueryReturnedNoRows` while propagating SQLite and `CheckpointStatus` parse errors.
  2. **Explicit scheduled range & boundary gaps:** Wired `scheduled_from_block`, `scheduled_to_block`, and `trailing_latest_block` into `bot/src/main.rs` and `build_and_persist_session_completeness_report` so leading and trailing gaps are measured against the full expected range.
  3. **Delayed & unrecovered block accounting:** Tracked `session_delayed_blocks` and `session_unrecovered_blocks` in `bot/src/main.rs`, and enforced `delayed_blocks == 0` alongside `missing_blocks == 0`, `unrecovered_blocks == 0`, and `failures.total() == 0` for `CompletenessStatus::Complete`.
  4. **Strictly contiguous checkpoints:** Added `checkpoint_completed_blocks` table and contiguous `last_completed_block` advancement in `DataCompletenessStore::mark_block_completed` so out-of-order block completions cannot skip earlier incomplete blocks.
  5. **Overflow-safe arithmetic & failure classification:** Switched range arithmetic in `BlockCoverageMetrics::from_observed_sets` to checked `u64` (`checked_sub`/`checked_add`), used `saturating_add` in `FailureBreakdown`, added `CheckpointStatus` enum (`InProgress`, `Complete`, `Incomplete`), and added `"transport"` matching in `classify_data_failure` for `DataFailureKind::TransportError`.
  6. **Tests:** Added `test_coverage_confidence_delayed_gate_and_overflow_bounds` and `test_out_of_order_checkpoints_and_db_error_propagation` in `crates/shared/src/completeness.rs`, plus `test_production_completeness_range_gaps_delayed_and_checkpoint_persistence` in `bot/src/main.rs`.
- **Verification:** `cargo test --workspace --locked --offline` (`75 passed, 0 failed`: 4 in `candidate_replay.rs`, 17 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 15 in `monitor`, 21 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`35.88s`, exit code `0`); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 85: Phase 0.7.0.2 — Durable Acquisition Checkpoints and Evidence-Based Failure Classification (`8ff66b0`)
- **CI on `8ff66b0`:** GitHub Actions run `50815988051` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50815988051`) completed with `conclusion=success` (Foundry Test Suite: 23s, Rust Test Suite: 1m11s).
- **Durable Acquisition Checkpoints (`crates/shared/src/completeness.rs`, `crates/shared/src/config.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  1. Added optional `ACQUISITION_FROM_BLOCK`, `ACQUISITION_TO_BLOCK`, and `ACQUISITION_DATASET_KIND` (default `"shadow_realtime_monitor"`) to `SystemConfig` with strict validation (`to >= from`, `to` requires `from`, non-empty `dataset_kind`).
  2. Added `CheckpointPersistenceWorker` (bounded `sync_channel`, non-blocking `try_send` with `queue_full_events` counter and backpressure fallback so updates are never silently lost, explicit `write_errors` + `last_error` tracking, and `shutdown_and_drain()` error propagation).
  3. Added `run_resumable_acquisition_range` in `crates/monitor/src/lib.rs` calling `DataCompletenessStore::next_resume_block` on startup (failing closed on corrupted/invalid checkpoint DB), persisting each completed block during acquisition, and leaving the contiguous cursor behind any failed block.
  4. Wired `CheckpointPersistenceWorker` into `bot/src/main.rs` (`telem_handle`) so live `ExactBlock` scans are checkpointed to SQLite during acquisition (anchored with `OPEN_ENDED_RANGE_END` for live streaming or `(from_blk, to_blk)` for explicit ranges), verified `next_resume_block` on startup when explicit range is configured, and drained all pending writes on shutdown.
  5. Added `RangeSource` (`ExplicitlyRequested`, `ObservedSessionWindow`) to `ChainCompletenessReport` and `completeness_reports` (with `PRAGMA table_info` migration) so reports distinguish externally requested ranges from inferred session windows.
- **Evidence-Based Failure Classification (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  1. Upgraded `RpcBatchResult`, `BlockScanFailed`, and `RecoveryOutcome` to carry structured `DataFailureKind` and redacted/truncated diagnostic error context (`sample_error` / `error_summary`).
  2. Removed all hard-coded `"rpc transport/provider error"` and `"rpc block scan failed"` strings from `bot/src/main.rs`; `execute_multicall_chunks`, `run_ws_monitor`, `run_resumable_acquisition_range`, and `recover_missed_blocks_with` classify actual redacted RPC errors via `classify_data_failure`, and missing-evidence non-429 errors fall back to `DataFailureKind::UnknownRpcError`.
  3. Deduplicated `BlockScanFailed` in `session_failed` by `(chain_id, block_number)` so retries do not inflate unique failed-block counts while preserving attempt counters.
- **Tests Added:**
  - `crates/shared/src/completeness.rs`: `test_checkpoint_worker_queue_saturation_write_failure_and_clean_drain`.
  - `crates/monitor/src/lib.rs`: `test_resumable_acquisition_interruption_restart_and_resume`, `test_resumable_acquisition_failure_never_skips_gap_and_classifies_errors`, `test_recovery_retries_classify_error_and_succeed_after_earlier_failure`.
  - `bot/src/main.rs`: `test_production_evidence_based_failure_classification_and_unknown_fallback`, `test_production_restart_leading_trailing_gaps_and_delayed_recovery`.
- **Verification:** `cargo test --workspace --locked --offline` (`81 passed, 0 failed`: 4 in `candidate_replay.rs`, 19 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 18 in `monitor`, 22 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`18.50s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 86: Phase 0.7.0.2.1 — Live Restart Recovery and Lossless Checkpoint Delivery (`19f25af`)
- **CI on `19f25af`:** GitHub Actions run `50818035973` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50818035973`) completed with `conclusion=success` (Foundry Test Suite: 28s, Rust Test Suite: 1m11s).
- **Live Restart Recovery (`crates/shared/src/completeness.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  1. Added `DataCompletenessStore::latest_live_stream_checkpoint` and `DataCompletenessStore::initialize_live_baseline` using `(range_start, OPEN_ENDED_RANGE_END)` as the stable live-stream checkpoint identity, failing closed on corrupt/inaccessible checkpoint state.
  2. Added `prepare_and_backfill_live_stream` in `crates/monitor/src/lib.rs` and wired it into `run_ws_monitor`: on startup, fetches chain head, loads the previous live cursor (or persists the initial baseline at `current_head` without claiming coverage before it), backfills missed downtime blocks `resume_from..=current_head`, and marks backfilled blocks in `RecoveryCoordinator` so the live WS loop does not race with or duplicate backfill.
- **Lossless Checkpoint Delivery (`crates/shared/src/completeness.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  1. Split `CheckpointPersistenceWorker` into a cloneable `CheckpointPersistenceHandle` + worker join, passing `CheckpointPersistenceHandle` directly to `monitor::run_monitor`, `run_ws_monitor`, `run_resumable_acquisition_range`, `prepare_and_backfill_live_stream`, and `rec_handle`.
  2. Removed checkpoint persistence from `telem_rx` so saturated/lossy telemetry channels can never drop durable block completions; added fail-fast `write_errors > 0` check in `CheckpointPersistenceHandle::enqueue_block_completed`.
- **Retry Failure Evidence (`crates/shared/src/types.rs`, `crates/monitor/src/lib.rs`, `bot/src/main.rs`):**
  1. Added `PipelineTelemetryEvent::RecoveryRetryAttemptFailed` emitted on every failed attempt inside `recover_missed_blocks_with` with its actual `DataFailureKind` and redacted error summary.
  2. Recorded every failed retry attempt in `LatencyTelemetryAggregator::session_failures` and `recovery_retry_failures` without inflating `session_failed` or marking subsequently recovered blocks as unrecovered, while avoiding double-counting the final attempt on exhausted recovery.
- **Shutdown Error Propagation (`bot/src/main.rs`):**
  1. Updated `mon_handle` and `telem_handle` to return `Result<()>` propagated by `main()`, and extracted `run_shutdown_persistence_sequence` so `checkpoint_worker.shutdown_and_drain()` drains all pending writes **before** evaluating and saving the final completeness report, propagating both checkpoint drain and report-save failures.
- **Tests Added:**
  - `crates/monitor/src/lib.rs`: `test_live_stream_baseline_restart_and_downtime_backfill`, `test_telemetry_channel_saturation_without_checkpoint_loss`, `test_checkpoint_persistence_failure_prevents_durable_completion`, `test_recovery_preserves_all_failed_attempt_categories_on_success`.
  - `bot/src/main.rs`: `test_recovery_exhausted_retries_and_unique_failed_accounting`, `test_shutdown_persistence_errors_propagate_to_result`, `test_clean_shutdown_drains_checkpoints_before_report`.
- **Verification:** `cargo test --workspace --locked --offline` (`88 passed, 0 failed`: 4 in `candidate_replay.rs`, 22 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 22 in `monitor`, 22 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`37.10s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 87: Phase 0.7.0.2.2 — Gap-Free Live Subscription Handoff and Backfill Retry (`ca5d043`)
- **CI on `ca5d043`:** GitHub Actions run `50820102276` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50820102276`) completed with `conclusion=success` (Foundry Test Suite: 24s, Rust Test Suite: 1m13s).
- **Gap-Free WebSocket Startup Handoff (`crates/monitor/src/lib.rs`):**
  1. Reordered `run_ws_monitor` to subscribe to WebSocket `newHeads` and spawn `recv_handle` (buffering live headers into `blk_rx`) **before** fetching the HTTP chain head (`http_provider.get_block_number()`).
  2. Added `LiveBackfillResult` and `reconcile_startup_handoff(...)`: marks `succeeded_blocks` in `RecoveryCoordinator`, schedules `failed_blocks` via `RecoveryCoordinator::try_enqueue` (bounded retries + typed failure classification + direct checkpointing on recovery), seeds `BlockDeliveryTracker::last_seen_block = Some(reconciled_head)`, deduplicates buffered WS headers `<= reconciled_head`, and processes the latest post-head header while enqueuing any intermediate gap blocks.
- **Cooperative Non-Blocking Checkpoint Backpressure (`crates/shared/src/completeness.rs`, `crates/monitor/src/lib.rs`):**
  1. Added non-blocking `CheckpointPersistenceHandle::try_enqueue_block_completed` (returning `Ok(true)`/`Ok(false)` on bounded queue full with `queue_full_events` tracking, and failing fast on `write_errors > 0`).
  2. Added `enqueue_checkpoint_lossless` in `crates/monitor/src/lib.rs` yielding cooperatively via `tokio::time::sleep(Duration::from_millis(1)).await` on queue saturation so Tokio runtime workers are never blocked and sibling monitoring tasks are never starved.
- **Tests Added (`crates/monitor/src/lib.rs`):**
  - `test_handoff_scenarios_head_equality_gaps_buffered_and_duplicates` (blocks arriving between head & WS subscription, multiple blocks buffered during backfill, WS header == reconciled head, WS header several blocks beyond head, duplicate headers already covered by backfill).
  - `test_failed_backfill_block_recovered_and_exhausted_retries` (failed backfill block recovered & advancing cursor vs exhausted retries keeping cursor blocked).
  - `test_async_checkpoint_queue_saturation_no_starvation` (capacity=1 queue saturation with concurrent Tokio sibling task making progress without starvation).
  - `test_restart_after_partial_backfill_resumes_from_first_incomplete_block` (partial backfill restart resuming at first genuinely incomplete block).
- **Verification:** `cargo test --workspace --locked --offline` (`92 passed, 0 failed`: 4 in `candidate_replay.rs`, 22 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 26 in `monitor`, 22 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`37.41s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 88: Phase 0.7.0.2.3 — Lossless Recovery Scheduling and Failed Realtime Scan Recovery (`adf0165`)
- **CI on `adf0165`:** GitHub Actions run `50822103273` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50822103273`) completed with `conclusion=success` (Rust Test Suite: 1m6s, Foundry Test Suite: 22s).
- **Lossless Recovery Scheduling (`crates/monitor/src/lib.rs`):**
  1. Added `RecoveryEnqueueStatus` (`Enqueued`, `AlreadyCoveredOrScheduled`, `QueueFull`, `ChannelClosed`) and `RecoveryCoordinator::enqueue_lossless`, distinguishing already-covered/pending/in-flight blocks from bounded queue saturation (`QueueFull`).
  2. Applied cooperative async backpressure (`tokio::time::sleep(Duration::from_millis(1)).await`) on `QueueFull` with `queue_full_events` tracking rather than dropping failed backfill or gap blocks; updated `reconcile_startup_handoff` and `run_ws_monitor` gap handling to use `enqueue_lossless`.
- **Failed Startup-Handoff & Realtime Exact-Block Scan Recovery (`crates/monitor/src/lib.rs`):**
  1. Extracted `handle_exact_block_scan_outcome` shared by `pending_startup_ev` and the `run_ws_monitor` realtime loop.
  2. On scan failure, classifies and emits `BlockScanFailed` without marking the block scanned or checkpointed, and immediately schedules it through `RecoveryCoordinator::enqueue_lossless` so later sequential headers cannot hide the gap; recovery success persists via `enqueue_checkpoint_lossless`, and exhausted retries leave the SQLite contiguous cursor blocked.
- **Tests Added (`crates/monitor/src/lib.rs`):**
  - `test_lossless_reconcile_backfill_and_gap_under_queue_saturation` (capacity=1 recovery queue saturated with failed backfill + intermediate gap blocks, drained concurrently while sibling Tokio task makes progress).
  - `test_startup_handoff_and_realtime_scan_failures_recover_or_stay_blocked` (failed startup-handoff scan recovered, exhausted retries keeping cursor blocked, and failed ordinary realtime scan recovered even after later blocks succeed).
  - `test_duplicate_failure_and_shutdown_with_pending_recovery` (duplicate failure scheduling deduplicated, and worker shutdown with unfinished work never marks blocks scanned or advances durable checkpoint).
- **Verification:** `cargo test --workspace --locked --offline` (`95 passed, 0 failed`: 4 in `candidate_replay.rs`, 22 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 29 in `monitor`, 22 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`33.85s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 89: Phase 0.7.0.2.4 — Startup Recovery Deadlock, Checkpoint Truthfulness, and Shutdown Safety (`85c3507`)
- **CI on `85c3507`:** GitHub Actions run `50824673821` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50824673821`) completed with `conclusion=success` (Foundry Test Suite: 24s, Rust Test Suite: 1m13s).
- **Startup Deadlock Elimination (`crates/monitor/src/lib.rs`):**
  1. Extracted `spawn_recovery_worker` and spawned `rec_handle` **after** WS `subscribe_blocks()` + `recv_handle` and **before** `prepare_and_backfill_live_stream` and `reconcile_startup_handoff`, passing `live_stream_start` via `watch::channel::<Option<u64>>(None)` so startup backlogs exceeding `RECOVERY_QUEUE_CAPACITY` drain concurrently with zero deadlock.
  2. Made `RecoveryCoordinator::enqueue_lossless` interruptible via `shutdown_rx` (`tokio::select!` on `shutdown_rx.changed()` + cooperative 1ms sleep) so a shutdown request immediately terminates a producer waiting on a full recovery channel.
- **Checkpoint Truthfulness & Shutdown Safety (`crates/shared/src/completeness.rs`, `crates/monitor/src/lib.rs`):**
  1. Added `CheckpointPersistenceHandle::try_enqueue_block_completed_with_ack` (`Arc<AtomicU8>`: `0`=pending, `1`=SQLite commit ok, `2`=SQLite write failed) and `enqueue_checkpoint_lossless_confirmed` so recovery and exact-block scan handlers await genuine SQLite commit confirmation without blocking Tokio runtime threads.
  2. Extracted `process_recovery_block`: separates scan success from durable checkpoint confirmation, handles mid-scan cancellation via `tokio::select!` (`finish_work(missed, false)`), never calls `finish_work(missed, true)` if checkpoint persistence fails, and propagates persistence errors through `rec_handle` to `run_ws_monitor` shutdown (`drop(rec_tx)` + `rec_handle.await??`).
- **Regression Tests Added (`crates/monitor/src/lib.rs`):**
  - `test_startup_backlog_exceeding_capacity_does_not_deadlock_with_active_worker` (Tests A & B: 15 failed backfill + 3 gap blocks on capacity=1 channel with active recovery worker).
  - `test_shutdown_while_waiting_on_full_recovery_queue_terminates_cleanly` (Test C).
  - `test_recovery_checkpoint_persistence_failure_prevents_scanned_and_propagates` (Test D).
  - `test_recovery_cancellation_during_inflight_scan_leaves_block_recoverable` (Test E).
  - `test_closed_recovery_channel_and_duplicate_saturation_bounds` (Test F).
- **Verification:** `cargo test --workspace --locked --offline` (`100 passed, 0 failed`: 4 in `candidate_replay.rs`, 22 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 34 in `monitor`, 22 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`38.94s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 90: Phase 0.7.0.2.5 — Structured Monitor Lifecycle and Production Startup Integration Tests (`c801a9c`)
- **CI on `c801a9c`:** GitHub Actions run `50835387358` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50835387358`) completed with `conclusion=success` (Foundry Test Suite: 25s, Rust Test Suite: 1m14s).
- **Structured Monitor Lifecycle Cleanup (`crates/monitor/src/lib.rs`):**
  1. Extracted `run_ws_monitor_lifecycle` as the shared production orchestration called by `run_ws_monitor` and integration tests.
  2. Wrapped the post-spawn monitor body in a single `async` block with zero early `?` bypassing cleanup, monitored `rec_handle` inside the realtime `tokio::select!` loop so worker errors/panics immediately terminate the monitor, and added centralized bounded cleanup that aborts + joins `recv_handle` and drains/joins `rec_handle` on every exit path while preserving original errors and reporting cleanup failures.
- **Checkpoint Worker-Exit Acknowledgement Guard (`crates/shared/src/completeness.rs`, `crates/monitor/src/lib.rs`):**
  1. Added `worker_exited: Arc<AtomicBool>` with a `Drop` guard (`WorkerExitGuard`) in `CheckpointPersistenceWorker` so panics or unexpected thread exits always signal termination.
  2. Updated `enqueue_checkpoint_lossless_confirmed` to check `cp.is_worker_exited()` so no pending acknowledgement can wait forever.
- **Production Orchestration Integration Tests Added (`crates/monitor/src/lib.rs`):**
  - `test_prod_orchestration_startup_backlog_exceeds_capacity_no_deadlock` (Tests A & B)
  - `test_prod_orchestration_http_head_failure_stops_and_joins_tasks` (Test C)
  - `test_prod_orchestration_backfill_failure_stops_and_joins_tasks` (Test D)
  - `test_prod_orchestration_reconcile_failure_stops_and_joins_tasks` (Test E)
  - `test_prod_orchestration_recovery_worker_failure_propagates_and_stops_receiver` (Test F)
  - `test_prod_orchestration_normal_shutdown_stops_tasks_and_keeps_pending_unmarked` (Tests G & H)
  - `test_checkpoint_ack_fails_if_worker_terminates_unexpectedly` (Requirement 3)
- **Verification:** `cargo test --workspace --locked --offline` (`107 passed, 0 failed`: 4 in `candidate_replay.rs`, 22 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 41 in `monitor`, 22 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`44.16s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 91: Phase 0.7.0.2.5 Follow-up — Real Worker-Panic and Pending-Acknowledgement Tests (`93ac014`)
- **CI on `93ac014`:** GitHub Actions run `50839071103` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50839071103`) completed with `conclusion=success` (Foundry Test Suite: 20s, Rust Test Suite: 1m16s).
- **Deterministic Real Worker-Panic Hook (`crates/shared/src/completeness.rs`):**
  - Added `CheckpointPersistenceWorker::spawn_with_panic_on_block_for_test` (`spawn_internal`) which panics on the real worker OS thread immediately after dequeuing the target block and before SQLite commit or `ack` update, exercising `WorkerExitGuard::drop()`.
- **Real Worker-Panic Tests Added (`crates/monitor/src/lib.rs`):**
  - `test_real_checkpoint_worker_panic_after_dequeue_unblocks_ack_and_preserves_cursor`: confirms block `100` commits, block `101` panics the real worker thread after dequeue, `WorkerExitGuard::drop()` sets `worker_exited = true`, `enqueue_checkpoint_lossless_confirmed` returns `Err` within 2s, `shutdown_and_drain()` returns `Err`, and SQLite cursor stays at `Some(100)`.
  - `test_prod_orchestration_recovery_worker_panic_during_startup_backpressure`: recovery worker panics on startup block `1001` with `rec_capacity=1` and 15 failed backfill blocks; `run_ws_monitor_lifecycle` exits promptly with `Err`, stops & joins `recv_handle`, and keeps SQLite cursor at `Some(1000)`.
  - `test_prod_orchestration_recovery_worker_panic_during_normal_monitoring`: recovery worker panics on gap block `1002` during normal monitoring; `tokio::select!` detects the panic, returns `Err`, stops & joins `recv_handle`, and keeps SQLite cursor at `Some(1001)`.
- **Verification:** `cargo test --workspace --locked --offline` (`110 passed, 0 failed`: 4 in `candidate_replay.rs`, 22 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 44 in `monitor`, 22 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`45.86s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.


### Step 92: Phase 0.7.0.2.5 Cleanup — Scope Panic Hook to `#[cfg(test)]` & Direct Panic Assertion (`9a67f89`)
- **CI on `9a67f89`:** GitHub Actions run `50841300715` (`https://github.com/Krrish-Rebba/cryp/actions/runs/50841300715`) completed with `conclusion=success` (Rust Test Suite: 1m29s, Foundry Test Suite: 24s).
- **Cleanup (`crates/shared/src/completeness.rs`, `crates/monitor/src/lib.rs`):**
  1. Removed `pub fn spawn_with_panic_on_block_for_test` from the production API in `crates/shared/src/completeness.rs`, scoping it to `#[cfg(test)]`.
  2. Moved `test_real_checkpoint_worker_panic_after_dequeue_unblocks_ack_and_preserves_cursor` into `crates/shared/src/completeness.rs` (`mod tests`), verifying `WorkerExitGuard::drop()` sets `worker_exited = true` after real thread panic on block `101` while `ack_101` remains `0` and the SQLite cursor stays at `Some(100)`.
  3. Strengthened `test_prod_orchestration_recovery_worker_panic_during_startup_backpressure` in `crates/monitor/src/lib.rs` to assert `err_msg.contains("Recovery worker panicked")` directly.
- **Verification:** `cargo test --workspace --locked --offline` (`110 passed, 0 failed`: 4 in `candidate_replay.rs`, 22 in `main.rs`, 15 in `mev_evidence.rs`, 1 in `executor`, 43 in `monitor`, 23 in `shared`, 2 in `simulator`); `cargo build --release --workspace --locked --offline` (`46.45s`, exit code `0`, zero warnings in project crates); Foundry CI passed. `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 93: Phase 0.7.0.2.5 Final Cleanup — Remove Public Test Hook & Restore Pending-Ack Waiter Tests (`f7e2011`)
- **Problem / Review Findings:**
  1. `CheckpointPersistenceHandle::simulate_worker_exit_for_test()` in `crates/shared/src/completeness.rs` was exposed as a `#[doc(hidden)] pub fn` in the production library API.
  2. The relocated checkpoint panic test in `crates/shared/src/completeness.rs` no longer directly awaited an already-pending `enqueue_checkpoint_lossless_confirmed()` / `await_checkpoint_ack()` caller while the worker panicked or exited.
- **Changes Implemented:**
  - `crates/shared/src/completeness.rs`:
    - Removed `simulate_worker_exit_for_test()` from `CheckpointPersistenceHandle`.
    - Updated `test_real_checkpoint_worker_panic_after_dequeue_unblocks_ack_and_preserves_cursor` to spawn a concurrent `std::thread::spawn` waiter polling `ack_101` and `is_worker_exited()` while block `101` panics the real worker thread, verifying the already-pending waiter returns `Err` (`"terminated unexpectedly"`), `is_worker_exited()` is `true`, `ack_101 == 0`, subsequent enqueue fails, `shutdown_and_drain()` returns `Err` (`"panicked"`), and the SQLite cursor stays at `Some(100)`.
  - `crates/monitor/src/lib.rs`:
    - Extracted `async fn await_checkpoint_ack<F>(ack: &AtomicU8, is_worker_exited: F, block_number: u64) -> Result<()>` called by `enqueue_checkpoint_lossless_confirmed`.
    - Updated `test_checkpoint_ack_fails_if_worker_terminates_unexpectedly` to spawn a concurrent Tokio task already waiting inside `await_checkpoint_ack` before a sibling task sets `exited = true` after 15ms, asserting it unblocks within 1s with `Err` (`"terminated unexpectedly"`).
- **Verification:**
  - Local: `cargo test --workspace --locked --offline` (`110 passed, 0 failed`: `4` in `candidate_replay.rs`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `1` in `executor`, `43` in `monitor`, `23` in `shared`, `2` in `simulator`, `0` in `backtest`, `0` in `discovery`).
  - Local: `cargo build --release --workspace --locked --offline` (exited `0`, zero warnings in project crates).
  - GitHub Actions CI run `50993310039` on commit `f7e2011ff02cb0724dff030db9d051e4ef33a547`: both `Foundry Test Suite` (ID `157428744261`) and `Rust Test Suite` (ID `157428744901`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 94: Phase 0.7.1 — Pool State Reconstruction, Canonical Event Ordering, Reorg Rollback & RPC Validation (`4d2c366`)
- **Objective:** Establish reliable, fail-closed pool-state reconstruction before feeding pool state into opportunity detection, while remaining strictly read-only (`DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital).
- **Changes Implemented:**
  - `crates/shared/src/pool_state.rs` (exported via `crates/shared/src/lib.rs`):
    - **Canonical Pool Identity (`PoolId`):** Enforces `token0 < token1`, non-zero addresses, and protocol-specific metadata (`UniswapV2`, `UniswapV3`, `AerodromeV2`, `AerodromeCL`).
    - **Canonical Event Decoding & Ordering (`decode_pool_log`, `PoolEventKey`):** Decodes `UniswapV2` `Sync(uint112,uint112)`, `AerodromeV2` `Sync(uint256,uint256)`, and `UniswapV3`/`AerodromeCL` `Swap`, `Mint`, and `Burn` events; rejects missing block/tx/log metadata and `removed == true` logs; sorts and deduplicates events by `(block_number, tx_index, log_index)`.
    - **Protocol-Specific Transitions & Atomic Block Commit (`PoolStateStore::apply_block_logs`):** Stages transitions in a temporary working copy and commits atomically at the block boundary; tracks CL active liquidity and `tick_liquidity_net` across `Swap`, `Mint`, and `Burn`.
    - **Block Consistency & Fail-Closed Detector Gate (`usable_pool_state`, `usable_pools_at`):** Detects block gaps and transition errors, marking affected pools `Unavailable` so stale, uninitialized, or incomplete pool state can never silently enter opportunity detection.
    - **Reorg Handling (`rollback_from_block`):** Retains bounded pre-block snapshots (`DEFAULT_MAX_REORG_HISTORY = 64`), detects parent-hash mismatches or conflicting block hashes, rolls back invalidated blocks, and marks pools `Unavailable(ReorgHistoryExhausted)` if the fork depth exceeds retained history.
    - **Independent RPC Validation (`fetch_pool_state_at_block`, `validate_pool_against_rpc`, `compare_pool_states`):** Uses protocol-accurate `sol!` bindings (including Aerodrome Slipstream's 6-tuple `slot0` without `feeProtocol`) to compare reconstructed state against independent RPC reads at exact block boundaries, marking any mismatch `Unavailable(RpcStateMismatch)`.
  - `bot/src/bin/pool_state_validate.rs`:
    - Read-only CLI tool for validating reconstructed pool states against independent Base Mainnet RPC reads across block ranges with configurable `--pace-ms` and `--checkpoint-every`.
- **Verification:**
  - Local `cargo test --workspace --locked --offline`: `120` tests passed, `0` failed (`32` in `shared`, including `9` new `pool_state` unit tests; `1` in `pool_state_validate.rs`; `43` in `monitor`; `22` in `main.rs`; `15` in `mev_evidence.rs`; `4` in `candidate_replay.rs`; `2` in `simulator`; `1` in `executor`; `0` in `backtest` and `discovery`).
  - Local `cargo build --release --bin pool_state_validate --locked --offline`: exited `0`.
  - Live read-only Base Mainnet validation (`pool_state_validate.exe --rpc-url https://base-rpc.publicnode.com --blocks 3 --checkpoint-every 3 --pace-ms 300`): initialized `0xd0b53d9277642d899df5c87a3966a349a798f224` (`UniswapV3`) and `0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59` (`AerodromeCL`) at block `74518529`, applied blocks `74518530`–`74518532`, and passed RPC boundary validation for both pools at block `74518532`.
  - GitHub Actions CI run `51528000916` on commit `4d2c3661c05840d32a1b650d812e46d87081716d`: both `Foundry Test Suite` (ID `159247281307`) and `Rust Test Suite` (ID `159247281768`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 95: Phase 0.7.1.1 — Concentrated Liquidity State Completeness & 4-Protocol Live RPC Validation (`7950157`)
- **Objective:** Close the concentrated-liquidity tick-completeness gap identified in Phase 0.7.1 review and validate all four supported protocols (`UniswapV2`, `AerodromeV2`, `UniswapV3`, `AerodromeCL`) against independent Base Mainnet RPC reads across multiple block boundaries.
- **Changes Implemented:**
  - `crates/shared/src/pool_state.rs`:
    - **Baseline Tick-Bitmap Loading (`fetch_cl_initialized_ticks`, `cl_full_word_range`):** Queries `tickBitmap(int16)` and `ticks(int24)` across the full CL word range at the exact baseline block via `IMulticall3State::aggregate3` (`0xcA11bde05977b3631167028862bE2a173976CA11`), using protocol-specific `sol!` decoders (8-tuple `ticks()` for Uniswap V3, 10-tuple `ticks()` with `stakedLiquidityNet` for Aerodrome Slipstream CL).
    - **Explicit Tick Completeness (`TickMapCompleteness`, `TickLiquidityState`):** Stores `tick_completeness` (`Complete { word_min, word_max, initialized_ticks }` vs `Incomplete { reason }`) and `ticks: BTreeMap<i32, TickLiquidityState>` (`liquidity_gross`, `liquidity_net`) in `UniswapV3` / `AerodromeCL` state.
    - **Fail-Closed Gate (`initialize_pool`, `usable_pool_state`):** Any CL pool with `TickMapCompleteness::Incomplete` is marked `Unavailable(UnavailableReason::IncompleteTickMap)` and refused by `usable_pool_state` / `usable_pools_at`. Swaps moving outside the loaded word window also mark `tick_completeness` `Incomplete`.
    - **Mint/Burn Tick Lifecycle:** Updates both `liquidity_gross` and `liquidity_net` on `Mint`/`Burn` and removes ticks when `liquidity_gross == 0`.
    - **Full RPC Tick Validation (`compare_pool_states`):** Compares `tick_completeness` and every initialized tick's `liquidity_gross` and `liquidity_net` against independent RPC reads, marking any mismatch `Unavailable(RpcStateMismatch)`.
    - **Bidirectional Tick Crossing & Reorg Tests:** Added `simulate_cl_liquidity_at_tick`, `test_incomplete_cl_tick_map_is_never_usable_for_quoting`, `test_tick_crossings_bidirectional_mint_burn_and_reorg_replay`, and `test_compare_pool_states_detects_tick_mismatch_and_incomplete_ticks`.
  - `bot/src/bin/pool_state_validate.rs`:
    - Updated default Base Mainnet pool suite to cover all 4 protocols: Uniswap V2 (`0x88a43bbdf9d098eec7bceda4e2494615dfd9bb9c`), Aerodrome V2 (`0xcdac0d6c6c59727a65f871236188350531885c43`), Uniswap V3 (`0xd0b53d9277642d899df5c87a3966a349a798f224`), and Aerodrome CL (`0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59`).
- **Verification:**
  - Local `cargo test --workspace --locked --offline`: `122` tests passed, `0` failed (`34` in `shared`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - Live read-only Base Mainnet validation (`pool_state_validate.exe --rpc-url https://base-rpc.publicnode.com --blocks 6 --checkpoint-every 2 --pace-ms 300`):
    - Initialized all 4 pools at block `74522346` (`UniswapV3` loaded `2095` initialized ticks across words `-347..=346`; `AerodromeCL` loaded `293` initialized ticks across words `-35..=34`).
    - Applied blocks `74522347`–`74522352` and passed full RPC boundary validation for all 4 pools at blocks `74522348`, `74522350`, and `74522352`.
  - GitHub Actions CI run `51529895274` on commit `795015715756a0cca0bbea906b79cfdf042cca2f`: both `Foundry Test Suite` (ID `159253472414`) and `Rust Test Suite` (ID `159253472662`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 96: Phase 0.7.1.1 Fix — Fail Closed on Bitmap/Tick Storage Inconsistency (`c958a41`)
- **Problem / Review Finding:**
  - `fetch_cl_initialized_ticks()` previously skipped any bitmap-discovered tick whose `ticks()` call returned `initialized == false` or `liquidityGross == 0`, while still returning `TickMapCompleteness::Complete`.
- **Changes Implemented (`crates/shared/src/pool_state.rs`):**
  - Extracted `validate_and_decode_cl_tick_return(protocol, tick_idx, return_data)` and called it for every bitmap-discovered tick in `fetch_cl_initialized_ticks()`.
  - Enforced `initialized == true` and `liquidityGross > 0` for every set bitmap bit, returning an explicit error instead of silently skipping the tick or marking the tick map `Complete`.
  - Added `test_bitmap_discovered_tick_contradicting_storage_fails_closed` covering `initialized == false` (Uniswap V3 and Aerodrome CL), `liquidityGross == 0`, and valid tick decoding.
- **Verification:**
  - Local `cargo test --workspace --locked --offline`: `123` tests passed, `0` failed (`35` in `shared`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - Local `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51531473897` on commit `c958a418aa3cea04aa96b2e774d0573f8a51da7f`: both `Foundry Test Suite` (ID `159258617344`) and `Rust Test Suite` (ID `159258617702`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 97: Phase 0.7.2 — Transaction Cost Reconstruction & Strict Cost Provenance (`d3a0f14`)
- **Objective:** Reconstruct transaction costs from actual transaction receipts and block data while keeping actual L1 fees, L2 execution fees, priority fees, and estimates strictly distinct, and ensuring missing cost data remains `Unknown` rather than silently becoming zero.
- **Changes Implemented:**
  - `crates/shared/src/tx_cost.rs` (exported via `crates/shared/src/lib.rs`, with `serde_json = "1.0"` in `crates/shared/Cargo.toml`):
    - `ReconstructedAmount` (`Actual { wei, source }`, `Estimated { wei, source }`, `Unknown { reason }`) and `CostSource` (`ActualReceipt`, `ActualBlockAndReceipt`, `EstimatedGasPriceOracle`).
    - `CostCompleteness` (`ActualComplete`, `EstimateAssisted { notes }`, `Incomplete { missing }`).
    - `parse_receipt_cost_fields` and `reconstruct_tx_cost_from_parts`:
      - Reconstructs `l2_execution_fee`, `l2_base_fee`, `priority_fee_per_gas`, `priority_fee_total`, and `l1_data_fee` with `checked_mul`/`checked_add`.
      - Uses receipt `l1Fee` as authoritative `Actual` without overwriting with oracle estimates; only falls back to `IGasPriceOracleCost::getL1Fee` as `Estimated` when receipt `l1Fee` is absent.
      - Keeps `total_actual_only_wei` strictly `None` unless `CostCompleteness::ActualComplete`, and keeps `total_with_estimates_wei` `None` whenever any required component is `Unknown`.
      - Provides `net_profit_actual_wei` and `net_profit_with_estimates_wei` so net-profit evidence never treats missing costs as zero.
    - `reconstruct_tx_cost_from_rpc`: fetches `eth_getTransactionReceipt`, block `baseFeePerGas`, and (only if `l1Fee` is absent) `eth_getTransactionByHash` + historical `getL1Fee`.
  - `bot/src/bin/tx_cost_reconstruct.rs`:
    - Read-only CLI tool to reconstruct and inspect transaction costs from Base Mainnet receipts (`--tx <hash>` or `--sample-latest <n>`, optional `--gross-wei`, `--json`).
  - `crates/shared/src/pool_state.rs`:
    - Made `validate_and_decode_cl_tick_return` private (`fn`) per Phase 0.7.1.1 review cleanup note.
- **Verification:**
  - Local `cargo test --workspace --locked --offline`: `128` tests passed, `0` failed (`39` in `shared`, including `4` new `tx_cost` unit tests; `1` in `tx_cost_reconstruct.rs`; `1` in `pool_state_validate.rs`; `43` in `monitor`; `22` in `main.rs`; `15` in `mev_evidence.rs`; `4` in `candidate_replay.rs`; `2` in `simulator`; `1` in `executor`).
  - Live read-only Base Mainnet reconstruction (`tx_cost_reconstruct.exe --rpc-url https://base-rpc.publicnode.com --sample-latest 3` on block `74529987`):
    - Two system/deposit transactions (`effectiveGasPrice=0 < baseFeePerGas=5000000`) were fail-closed classified as `Incomplete` with `priority_fee_per_gas = Unknown`.
    - User transaction `0x63721f7d651b667baff5106b2ed422568cd7068a54f62dc64ea1ebae3f1e10c9` reconstructed as `ActualComplete` (`l2_fee=4971525418967`, `priority_fee_per_gas=16509557`, `l1_data_fee=1179835927`, `total_actual_only_wei=Some(4972705254894)`).
  - GitHub Actions CI run `51533743964` on commit `d3a0f1476f0c55899bae3fe3a2a00c63f6504f91`: both `Rust Test Suite` (ID `159265988494`) and `Foundry Test Suite` (ID `159265989015`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 98: Phase 0.7.2 Follow-Ups & Phase 0.7.3 — Independent Opportunity Verification (`36806e4`)
- **Objective:** Complete the two Phase 0.7.2 verification follow-ups (oracle fallback provenance and RPC-level tests) and implement Phase 0.7.3 Independent Opportunity Verification (verifying pool-state completeness, exact-block quotes, single-count flash fee, reconstructed transaction costs, and 31.2% VDA tax reserve) in read-only mode.
- **Changes Implemented:**
  - `crates/shared/src/tx_cost.rs` (and `tokio` dev-dependency in `crates/shared/Cargo.toml`):
    - Distinguished `CostSource::EstimatedGasPriceOracleRawTx` (from `eth_getRawTransactionByHash`, including RLP tx envelope) from `CostSource::EstimatedGasPriceOracleCalldataOnly` (from `tx.input` calldata only, explicitly annotated as excluding RLP envelope).
    - Added 4 deterministic mock-RPC tests: `test_rpc_receipt_with_l1_fee_never_calls_oracle`, `test_rpc_receipt_missing_l1_fee_calls_historical_oracle`, `test_rpc_missing_tx_or_input_keeps_l1_fee_unknown`, and `test_rpc_missing_historical_block_fails_closed`.
  - `crates/shared/src/opportunity_verifier.rs` (exported via `crates/shared/src/lib.rs`):
    - `verify_opportunity_with_evidence`: enforces `loan_amount_wei > 0`, `leg1.pool != leg2.pool`, `evaluation_block <= block_number + max_signal_age_blocks`, `PoolStateStore::usable_pool_state` (blocking uninitialized, stale, or incomplete CL tick maps), single-count flash-loan fee, fail-closed `CostCompleteness` (refusing `Incomplete` cost evidence and optionally `EstimateAssisted` costs), `POST_TAX_RETENTION` (31.2% tax reserve), and `min_net_profit_wei`.
    - `quote_leg_at_block`: independent exact-block read-only quoting across `UniswapV2`, `UniswapV3`, `AerodromeV2`, and `AerodromeCL`.
    - Added 4 unit tests covering `VerifiedProfitable`, `IncompleteTickMap` rejection, `IncompleteCostEvidence` rejection, `UnprofitableAfterTxCost`, `StaleSignal`, and `EstimateAssistedCostsDisallowed`.
  - `bot/src/bin/opportunity_verify.rs`:
    - Read-only CLI binary loading complete CL tick bitmaps at an exact Base Mainnet block, quoting both legs independently, estimating L1 + L2 costs, and reporting the `OpportunityVerificationReport`.
- **Verification:**
  - Local `cargo test --workspace --locked --offline`: `137` tests passed, `0` failed (`47` in `shared`, `1` in `opportunity_verify.rs`, `1` in `tx_cost_reconstruct.rs`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - Live read-only Base Mainnet run (`opportunity_verify.exe --rpc-url https://base-rpc.publicnode.com` at block `74532642`, `0.1 WETH` across Uniswap V3 and Aerodrome CL): loaded full CL tick bitmaps, quoted `leg1_out=154908045` -> `leg2_out=99891495660164482`, and rejected `NoGrossSpreadAfterFlashFee`.
  - GitHub Actions CI run `51535268318` on commit `36806e48a662716e7d0a54e783f714209dc9d45f`: both `Foundry Test Suite` (ID `159270927090`) and `Rust Test Suite` (ID `159270927467`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 99: Phase 0.7.3 Follow-Up — Exact Pool-to-Quote Identity, Integer Tax Arithmetic, Checked Overflow & Scenario-Assumption Labels (`1a4c334`)
- **Objective:** Resolve all four correctness findings from the independent review of `36806e4` before closing Phase 0.7.3.
- **Changes Implemented:**
  - `crates/shared/src/opportunity_verifier.rs`:
    - **Exact Pool-to-Quote Identity (`validate_pool_id_against_leg`, `verify_leg_pool_deployment_at_block`):**
      - `verify_opportunity_with_evidence` validates `pool_store.chain_id() == candidate.chain_id` and verifies each leg's `PoolRecord.id` against requested `token_in`/`token_out`, protocol, `fee_tier`, `tick_spacing`, and `stable`/`factory` (rejecting with `VerificationRejection::PoolQuoteIdentityMismatch` or `ChainIdMismatch`).
      - `quote_leg_at_block` calls `verify_leg_pool_deployment_at_block` before quoting, verifying `router_or_quoter.factory() == leg.factory` (for V2, V3, AeroCL) and `factory.getPair/getPool(...) == leg.pool` at exact `block_id`.
    - **Integer-Only Rational Tax Arithmetic (`compute_post_tax_net_wei`):** Replaced `f64` math with exact `U256` rational arithmetic (`688 / 1000`), rounding `post_tax_net_wei` conservatively downward and `tax_reserve_wei` upward, rejecting with `VerificationRejection::ArithmeticOverflow` if values exceed `i128::MAX`.
    - **Checked Overflow Handling (`checked_flash_fee_wei`, `checked_add`, `checked_sub`):** Replaced saturating math in flash-fee, repayment, and signal-age calculations with checked arithmetic that fails closed with `ArithmeticOverflow` or `EvaluationBeforeSignalBlock`.
    - **New Regression Tests:** Added `test_pool_quote_identity_mismatch_rejected`, `test_integer_tax_arithmetic_precision_and_overflow`, `test_flash_fee_and_repayment_checked_overflow_rejected`, `test_stale_signal_and_evaluation_before_signal_boundaries`, and `test_rpc_quote_leg_rejects_pool_deployment_mismatch`.
  - `bot/src/bin/opportunity_verify.rs`:
    - Passed real Base Mainnet factories (`UNI_V3_FACTORY = 0x33128a8fc17869897dce68ed026d694621f6fdfd`, `AERO_CL_FACTORY = 0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a`) so live RPC quoting verifies exact pool deployment identity.
    - Wrapped CLI output in an explicit `warning` + `scenario_assumptions` payload (`assumed_gas_units`, `assumed_priority_fee_wei`, `synthetic_l1_calldata_bytes`, `synthetic_l1_calldata_note`) and preserved `cost_is_actual_only: false`.
- **Verification:**
  - Local `cargo test --workspace --locked --offline`: `140` tests passed, `0` failed (`50` in `shared`, `1` in `opportunity_verify.rs`, `1` in `tx_cost_reconstruct.rs`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - Local `cargo build --release --workspace --locked --offline`: exited `0`.
  - Live read-only Base Mainnet run (`opportunity_verify.exe --rpc-url https://base-rpc.publicnode.com --json` at block `74536774`): verified exact pool deployment identity for both Uniswap V3 and Aerodrome CL pools, quoted `leg1_out=154667508` -> `leg2_out=99919528143681692`, and emitted `Rejected(NoGrossSpreadAfterFlashFee)` with explicit hypothetical scenario warning.
  - GitHub Actions CI run `51537475521` on commit `1a4c33486ea42cc9eadbba4c83e74256ae4babf0`: both `Foundry Test Suite` (ID `159278110580`) and `Rust Test Suite` (ID `159278110939`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 100: Phase 0.7.4 — Reproducible Historical Opportunity Replay (`fbe644a`)
- **Objective:** Establish reproducible, chronological, look-ahead-free historical opportunity replay from recorded pool events and historical block state, recording all evaluated and rejected candidates and separating hypothetical simulated execution from actual observed execution.
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs` (exported via `crates/shared/src/lib.rs`):
    - `HistoricalReplayDataset`, `RecordedBlockData`, `ReplayRouteSpec`, `ReplayCostAssumptions`, `EvaluatedCandidateRecord`, `HistoricalReplayReport`.
    - `EvidenceMode` (`HypotheticalSimulated` vs `ActualObservedExecution`) so simulated replay results are never misread as actual executed profit.
    - `compute_replay_manifest_hash`: computes a deterministic Keccak-256 manifest hash over `code_version`, `dataset`, `routes`, `loan_sizes_wei`, `policy`, and `cost_assumptions`.
    - `replay_historical_dataset`: validates strictly ascending block order, steps `PoolStateStore` block-by-block with zero look-ahead bias, reconstructs both swap legs at the same block (`quote_v2_constant_product_out` or exact-block `recorded_quotes`), applies `tx_cost` + `verify_opportunity_with_evidence`, and records every evaluated candidate and exact `rejection_breakdown`.
    - Added 2 unit tests: `test_replay_is_deterministic_reproducible_and_no_lookahead_bias` and `test_replay_gap_marks_pools_unavailable_and_records_rejection`.
  - `bot/src/bin/historical_replay.rs`:
    - Read-only CLI supporting `--record` (fetching baseline pool snapshots with full CL tick bitmaps, block headers, logs, exact-block quotes, and L1 oracle estimates into JSON) and offline deterministic `--dataset` replay.
- **Verification:**
  - Local `cargo test --workspace --locked --offline`: `143` tests passed, `0` failed (`52` in `shared`, `1` in `historical_replay.rs`, `1` in `opportunity_verify.rs`, `1` in `tx_cost_reconstruct.rs`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - Recorded 3-block Base Mainnet dataset (`74539837`–`74539840`) and ran `historical_replay.exe --dataset ...` twice offline: identical SHA-256 (`ADFAB5F826F182AA4EC48588895681CA1CC0253265FB16DE47C7062431FD2770`), `replay_manifest_hash=0x07526d3c48e53da46ccba63aca9fbc539db0fa08f7a8294fe958fe542a0ff829`, `blocks_replayed=3`, `candidates_evaluated=6`, `candidates_verified_profitable=0`, `candidates_rejected=6` (`NoGrossSpreadAfterFlashFee: 6`), `evidence_mode=HypotheticalSimulated`.
  - GitHub Actions CI run `51539353002` on commit `fbe644ad58e454f267c2cb0da40e8795e4ee8a73`: both `Rust Test Suite` (ID `159284239267`) and `Foundry Test Suite` (ID `159284239745`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 101: Phase 0.7.4.1 — Historical Replay Integrity, Financing Config, Quote Provenance, Git Revision Manifest & Checked Accounting (`363e867`)
- **Objective:** Address all independent-review findings on `fbe644a` before closing Phase 0.7.4.
- **Changes Implemented:**
  - `crates/shared/build.rs`: Captures `CRYP_GIT_SHA` and `CRYP_GIT_DIRTY` at compile time (`"UNKNOWN"`/`"unknown"` fallback if git metadata is unavailable).
  - `crates/shared/src/historical_replay.rs`:
    - **Explicit Financing Evidence (`FinancingConfig`, `FinancingFeeEvidence`):** Replaced hardcoded `flash_loan_fee_bps: 0` with `VerifiedOnChain`, `AssumedScenario`, or `Unknown`, plus block validity bounds (`valid_from_block`, `valid_to_block`). Unknown or out-of-window financing fees fail closed immediately as `IncompleteCostEvidence`.
    - **Recorded Quote Provenance & Integrity (`RecordedPairQuote`, `QuoteProvenanceSource`, `validate_recorded_quote`):** Enforces `chain_id`, `block_number`, `block_hash`, `pool`, `protocol`, `token_in`/`token_out`, `amount_in_wei`, and `QuoteProvenanceSource::ExactBlockRpcQuoter` before consuming any recorded quote.
    - **Exact Source Revision in Manifest (`SourceRevision`, `compute_dataset_hash`, `compute_replay_manifest_hash_with_revision`):** Includes `package_version`, `git_sha`, `git_dirty`, `dataset_hash`, `routes` (with `financing`), `loan_sizes_wei`, `policy`, and `cost_assumptions`.
    - **Checked Aggregate Accounting:** Replaced `saturating_add` on `total_hypothetical_post_tax_net_wei` and counters with `checked_add`, returning an explicit error on overflow.
    - **Cost Scenario Separation:** Added `cost_scenario_warning` and `cost_assumptions` (`l1_calldata_scenario_note`) to `HistoricalReplayReport`.
    - **Tests:** Added `test_nonzero_and_unknown_financing_fees`, `test_recorded_quote_provenance_and_tampering_rejected`, `test_manifest_hash_changes_with_git_revision_and_assumptions`, and `test_replay_aggregate_overflow_fails_explicitly`.
  - `bot/src/bin/historical_replay.rs`: Queries Balancer V2 `ProtocolFeesCollector.getFlashLoanFeePercentage()` on-chain at the baseline block when recording (falling back to `FinancingFeeEvidence::Unknown` on RPC error), records full `RecordedPairQuote` provenance, and replays offline from `dataset.financing`.
  - Workspace formatting: Ran `cargo fmt --all` across all Rust crates.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `147` tests passed, `0` failed (`56` in `shared`, `1` in `historical_replay.rs`, `1` in `opportunity_verify.rs`, `1` in `tx_cost_reconstruct.rs`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51541308030` on commit `363e8674c85d89e349451762c1310e62f0b93448`: both `Rust Test Suite` (ID `159290654548`) and `Foundry Test Suite` (ID `159290655070`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 102: Phase 0.7.4.2 — Per-Block Historical Financing Evidence & Conservative Next-Block Execution Model (`75b29fd`)
- **Objective:** Close the two remaining historical-validity gaps identified in the review of `363e867`: per-block historical financing fee verification and separation of observation time (`b`) from execution time (`b + 1`).
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs`:
    - **Per-Block Financing Evidence (`BlockFinancingEvidence`):** Moved financing evidence into `RecordedBlockData.financing` with `lender`, `block_number`, `block_hash`, `source_contract`, and `fee_evidence`. `BlockFinancingEvidence::fee_bps_for_block()` validates lender, exact `block_number`, and exact `block_hash`, failing closed as `IncompleteCostEvidence` if mismatched or `Unknown`.
    - **Conservative Next-Block Execution Model (`ConservativeNextBlock(obs=b, exec=b+1)`):**
      - Captures observation-time quotes at block `b` before advancing `PoolStateStore` to `b + 1`.
      - Applies `b + 1` events and evaluates both swap legs, per-block financing evidence, and execution costs against `b + 1` state.
      - Records `observation_block`, `execution_block`, `observation_leg1_out_wei`, and `observation_leg2_out_wei` in `EvaluatedCandidateRecord`, and tracks `candidates_with_observation_spread` separately from `candidates_with_execution_gross_spread`.
      - Fails closed when the next execution block is missing (`execution_block: None`), non-contiguous, or has a parent-hash inconsistency.
    - **Tests:** `test_next_block_execution_and_disappearing_spread_rejected`, `test_per_block_financing_fee_change_mismatch_and_unknown_rejected`, `test_no_future_block_lookahead_and_reproducibility`, `test_execution_parent_hash_inconsistency_fails_closed`, `test_manifest_hash_changes_with_git_revision_and_assumptions`, and `test_replay_aggregate_overflow_fails_explicitly`.
  - `bot/src/bin/historical_replay.rs`:
    - Queries Balancer V2 `ProtocolFeesCollector.getFlashLoanFeePercentage()` at every recorded block `b` (with `blk.header.hash`), storing `Unknown` if the historical RPC call fails.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `147` tests passed, `0` failed (`56` in `shared`, `1` in `historical_replay.rs`, `1` in `opportunity_verify.rs`, `1` in `tx_cost_reconstruct.rs`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51542560992` on commit `75b29fd1fa324ff1e6a900cd9f2e6ae088a671a2`: both `Rust Test Suite` (ID `159294773935`) and `Foundry Test Suite` (ID `159294774490`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 103: Phase 0.7.4.2 Cleanup — Remove `execution_delay_blocks` & Add Reorg/Gap/Financing Regression Tests (`3d38699`)
- **Objective:** Close the remaining configuration and regression-test items from the independent review of `75b29fd`.
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs` & `bot/src/bin/historical_replay.rs`:
    - Removed `execution_delay_blocks` from `ReplayCostAssumptions` so the report never implies configurable delay while the engine is explicitly one-block-only (`ConservativeNextBlock(obs=b, exec=b+1)`).
  - `crates/shared/src/historical_replay.rs` (tests):
    - Strengthened `test_execution_parent_hash_inconsistency_fails_closed` with an active arb spread at observation block `101` and parent-hash mismatch at execution block `102`, proving `candidates_verified_profitable == 0` and `PoolStateUnavailable` rejection.
    - Added `test_non_contiguous_execution_block_rejected_as_not_executable` (`blocks = [101, 103]`, missing `102`), proving `(101 -> 103)` rejects as `PoolStateUnavailable` and trailing `103` rejects with `execution_block == None`.
    - Strengthened `test_per_block_financing_fee_change_mismatch_and_unknown_rejected` to prove observation block `101`'s `0 bps` financing fee cannot rescue execution block `102` when `102` has `Unknown` financing evidence.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `148` tests passed, `0` failed (`57` in `shared`, `1` in `historical_replay.rs`, `1` in `opportunity_verify.rs`, `1` in `tx_cost_reconstruct.rs`, `1` in `pool_state_validate.rs`, `43` in `monitor`, `22` in `main.rs`, `15` in `mev_evidence.rs`, `4` in `candidate_replay.rs`, `2` in `simulator`, `1` in `executor`).
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51544975411` on commit `3d38699cbc1d55479157b71278a2342db791f4c6`: both `Rust Test Suite` (ID `159302765280`) and `Foundry Test Suite` (ID `159302765701`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 104: Phase 0.8.0 — Same-Chain Cross-DEX Arbitrage Research Runner & Initial Multi-Route Dataset (`d4cbc61`)
- **Objective:** Build and run a read-only multi-route, multi-loan-size same-chain cross-DEX arbitrage research pipeline on Base Mainnet to measure spread frequency, next-block persistence/decay, next-block competing pool activity, loan-size sensitivity, and hypothetical post-tax net profitability.
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs`:
    - Added `RouteResearchStats`, `LoanSizeResearchStats`, `ResearchSummary`, and `summarize_replay_report()` to aggregate `HistoricalReplayReport` and `HistoricalReplayDataset` into per-route and per-loan-size metrics (`observation_spreads`, `spreads_persisting_to_next_block`, `spreads_vanished_before_next_block`, `observation_spreads_with_next_block_pool_activity`, `verified_profitable_hypothetical`, `total_hypothetical_post_tax_net_wei`, `rejection_breakdown`, `research_verdict`, and `limitations`).
    - Added unit test `test_research_summary_tracks_decay_competition_and_loan_size_breakdown`.
  - `bot/src/bin/phase_0_8_research.rs`:
    - Added read-only CLI runner covering 6 directional WETH/USDC cross-DEX routes (`V2`, `V3(500)`, `AeroCL(100)`) and 4 loan sizes (`0.01`, `0.05`, `0.10`, `0.50` WETH) with per-block Balancer V2 `getFlashLoanFeePercentage()` queries, local V2 constant-product quoting (`quote_v2_constant_product_out`), CL quoting (`quote_leg_at_block`), and `ConservativeNextBlock(obs=b, exec=b+1)` replay evaluation.
- **Base Mainnet Empirical Run (Read-Only):**
  - Command: `phase_0_8_research.exe --rpc-url https://base-rpc.publicnode.com --blocks 6 --pace-ms 150`
  - Block range: `74565927..=74565933` (`6` blocks replayed, `0` gaps/reorgs)
  - Manifest hash: `0x6745dfcd0462094540733406639478aad9f272f2cbe621cb0e572c9d6a9ede9b`
  - Results: `144` route/size evaluations (`24` per route, `36` per loan size); `0` observation spreads; `0` spreads persisting to next block; `0` verified hypothetical profitable opportunities; `rejection_breakdown`: `NoGrossSpreadAfterFlashFee: 120`, `QuoteVerificationFailed: 24`.
  - Verdict: `NO_HYPOTHETICAL_NET_PROFITABLE_OPPORTUNITIES_OBSERVED`.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `150` tests passed, `0` failed.
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51553630421` on commit `d4cbc610e5457eca63ae74b03f48eaf5c21c36ac`: both `Rust Test Suite` (ID `159331406248`) and `Foundry Test Suite` (ID `159331406783`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 105: Phase 0.8.0.1 — Evaluation Accounting Corrections, Multi-Pool Two-Direction Registry, & Checkpointed Historical Collector (`8899601`)
- **Objective:** Address all Phase 0.8.0 independent review findings before expanding strategy work: separate trailing/missing execution blocks from quote failures, expand the WETH/USDC pool registry across all 4 Base DEX protocols and both borrow directions (`WETH->USDC` and `USDC->WETH`), and add explicit historical range parameters, chunked disk checkpoints, `--resume`, and retry/backoff.
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs`:
    - Added `EvaluationClassification` (`VerifiedProfitableHypothetical`, `GenuineUnprofitable`, `TrailingObservationNoNextBlock`, `MissingExecutionBlock`, `UnavailablePoolState`, `FinancingEvidenceFailure`, `QuoteVerificationFailure`, `IncompleteCostEvidence`, `OtherPolicyRejection`) on `EvaluatedCandidateRecord`.
    - Updated `replay_historical_dataset` & added `replay_historical_dataset_with_route_loans` so trailing/missing execution blocks and financing-evidence failures are never mislabelled as `QuoteVerificationFailed`, and USDC-borrowed routes convert ETH transaction costs to USDC raw units via `estimate_usdc_per_eth_raw_at_block` (failing closed as `IncompleteCostEvidence` if unavailable).
    - Expanded `ResearchSummary` (via `summarize_replay_report_with_window`) with `RateWithDenominator` (explicit numerator, denominator, missing-data count), `SpreadMagnitudeStats`, `DirectionResearchStats`, `TimeWindowResearchStats`, `CostProvenanceSummary`, and `observation_spreads_unevaluable_at_next_block` so missing/failed execution blocks are never counted as vanished spreads.
    - Added deterministic unit tests: `test_evaluation_classifications_and_missing_block_never_labeled_vanished` and `test_usdc_borrow_direction_and_per_window_breakdown`.
  - `bot/src/bin/phase_0_8_research.rs` (+ `bot/Cargo.toml`, `Cargo.lock`):
    - Replaced hardcoded 3-pool setup with `discover_and_validate_pools` across Uniswap V2, Aerodrome V2 (`stable=false/true`), Uniswap V3 (`100/500/3000/10000`), and Aerodrome Slipstream CL (`1/50/100/200/2000`), validating token pairs, liquidity, and CL tick completeness while recording excluded pools and reasons in `RouteRegistryReport`.
    - Generated both `WETH->USDC` and `USDC->WETH` directional routes with direction-appropriate loan schedules.
    - Added `--from-block`, `--to-block`, `--chunk-size`, `--window-blocks`, `--checkpoint-dir`, `--resume`, `--max-retries`, 10-address `eth_getLogs` chunking, fast-failing deterministic EVM reverts, and `CollectionCompletenessReport`.
    - Added unit tests: `test_parse_cli_args_range_and_resume`, `test_directional_routes_and_pool_validation`, and `test_checkpoint_save_and_resume_roundtrip`.
- **Base Mainnet Empirical Run (Read-Only, Resumed from Checkpoint):**
  - Command: `phase_0_8_research.exe --rpc-url https://base-rpc.publicnode.com --from-block 75097218 --to-block 75097221 --pace-ms 25 --chunk-size 2 --window-blocks 2 --checkpoint-dir <cp> --resume`
  - Registry: `12` validated WETH/USDC pools (`0` excluded, `12/12` factory lookups succeeded), `264` directional routes (`132` `WETH->USDC`, `132` `USDC->WETH`).
  - Completeness: `requested_from_block=75097218`, `requested_to_block=75097221`, `expected_execution_blocks=3`, `collected_execution_blocks=3`, `dataset_complete=true`, `resumed_from_checkpoint=true`.
  - Hashes: `dataset_hash=0x34d61733747d2edd3ea85da10e52335e3b532651dc247b64d8f40835635c302c`, `replay_manifest_hash=0x73cdc4ca0d737926a2caba5385201db79d741a1b4807034c31ddd6a0c577d890`.
  - Results: `3,168` total evaluations (`2,112` with valid next block, `1,056` trailing without next block); `0` observation spreads; `0` verified hypothetical profitable; `rejection_breakdown`: `NoGrossSpreadAfterFlashFee: 2104`, `QuoteVerificationFailed: 8` (`AeroV2(stable)` leg 2 reverts), `TrailingObservationNoNextBlock: 1056`.
  - Verdict: `NO_HYPOTHETICAL_NET_PROFITABLE_OPPORTUNITIES_OBSERVED`.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `154` tests passed, `0` failed.
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51809319904` on commit `88996014b8b25dbfc0fc070f1de143b3b096d5d0`: both `Rust Test Suite` (ID `160170380876`) and `Foundry Test Suite` (ID `160170381177`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 106: Phase 0.8.0.1.1 — Research Integrity Corrections (`2e73541`)
- **Objective:** Address all 6 research integrity findings from the Phase 0.8.0.1 review before collecting a longer historical dataset: checkpoint range/hash/continuity validation, 4-part registry coverage separation, deterministic execution-block USDC/ETH reference pricing, explicit RPC revert vs transient retry classification, quote-coverage accounting, and route-level missing-data rate consistency.
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs`:
    - **Deterministic USDC/ETH Reference Price (`ReferencePriceEvidence`, `select_execution_block_usdc_eth_reference_price`):** Replaced first-matching-quote and V2 reserve-ratio fallback with an order-independent median across `ExactBlockRpcQuoter` WETH->USDC quotes at the exact execution block (`amount_in_wei` in `0.001..=0.10 WETH`), rejecting synthetic, stale/mismatched, or >5% cross-pool divergent quotes, and recording `usdc_eth_reference_price` on `EvaluatedCandidateRecord` (failing closed as `IncompleteCostEvidence` when unavailable).
    - **Route-Level Missing-Data Consistency:** Tracked `missing_observation_quotes` and `missing_data_evaluations` consistently in `RouteResearchStats`, `DirectionResearchStats`, and `ResearchSummary` so `observation_spread_rate` and `spread_persistence_rate` always expose exact denominators and missing-data counts.
    - **Test:** Added `test_usdc_reference_price_order_independence_invalid_and_rounding` and updated `test_usdc_borrow_direction_and_per_window_breakdown`.
  - `bot/src/bin/phase_0_8_research.rs`:
    - **Checkpoint Integrity:** Added `CollectionConfigSnapshot`, `validate_checkpoint_resume()`, `validate_cached_block_continuity()`, and `--allow-extend-range` to validate `chain_id`, `baseline_block`, `baseline_block_hash`, `requested_to_block`, `collection_config`, and cached block parent-hash continuity on `--resume`.
    - **Separated Registry Coverage:** Split `RouteRegistryReport` into `factory_lookup_complete`, `identity_validation_complete`, `baseline_state_fetch_complete`, `liquidity_and_tick_validation_passed/excluded`, and `registry_fully_complete`.
    - **Retry Classifier:** Replaced `"spl"` substring heuristic with `classify_rpc_error()` (`DeterministicRevert` vs `Transient`), retrying transient/unknown errors with bounded backoff and failing fast only on explicit EVM revert indicators / JSON-RPC revert codes (`3`, `-32015`).
    - **Quote-Coverage Accounting:** Added `QuoteCoverageReport` and `QuoteCoverageBucket` (`compute_quote_coverage_report`) reporting expected, successful, failed, and missing quote evaluations with explicit denominator/missing-data rates globally and by protocol, borrow direction, route, and loan size.
    - **Tests:** Updated `test_checkpoint_save_and_resume_roundtrip` (mismatched end blocks, baseline hashes, deliberate `--allow-extend-range`, parent-hash continuity) and added `test_retry_classification_deterministic_vs_transient` and `test_quote_coverage_report_accounting`.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `157` tests passed, `0` failed.
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51964228675` on commit `2e73541a98ae0f6f87fb7122b15b303517708196`: both `Rust Test Suite` (ID `160664178263`) and `Foundry Test Suite` (ID `160664178545`) passed (`conclusion: success`).
- **Safety State & Limitations:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting. Longer historical dataset collection across the expanded universe remains the next step before any strategy conclusions.

---

## Step 107: Phase 0.8.0.1.2 — Reference Price, Coverage Semantics, & Checkpoint Identity Hardening (`e206cbf`)
- **Objective:** Close the four remaining research-integrity qualifications from the review of `2e73541` before running a longer Base Mainnet historical collection.
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs`:
    - **Multi-Pool USDC/ETH Reference Pricing (`select_execution_block_usdc_eth_reference_price`):** Now requires `&PoolStateStore` validation (`usable_pool_state`, matching `PoolId.protocol` and `(WETH, USDC)` tokens), at least `2` independently validated pools (`MIN_REFERENCE_PRICE_POOLS = 2`), intra-pool price impact `<= 200 bps` across `[0.001..=0.10 WETH]`, and cross-pool dispersion `<= 500 bps`. Records `independent_pool_count`, `min_pool_rate_raw`, `max_pool_rate_raw`, and `dispersion_bps` in `ReferencePriceEvidence`, failing closed as `IncompleteCostEvidence` (`USDC_ETH_REFERENCE_PRICE_INSUFFICIENT_POOLS`, `USDC_ETH_REFERENCE_PRICE_INCONSISTENT`, or `USDC_COST_CONVERSION_OVERFLOW`) without reserve-ratio fallback.
    - **Tests:** Expanded `test_usdc_reference_price_order_independence_invalid_and_rounding` to cover 1-pool rejection, 2-pool evidence, 3-pool median selection, quote-order invariance, 499 vs 501 bps divergence boundaries, invalid pool identity/provenance, and integer ceiling rounding/overflow; updated `test_usdc_borrow_direction_and_per_window_breakdown` with 2 validated reference pools.
  - `bot/src/bin/phase_0_8_research.rs`:
    - **Split Quote-Coverage Semantics:** Split `QuoteCoverageBucket` and `QuoteCoverageReport` into `successful_exact_block_rpc_quotes`, `successful_local_state_quotes` (Uniswap V2), `failed_quotes`, `missing_quotes`, `quote_coverage_rate`, and `rpc_only_coverage_rate`.
    - **Structured RPC Error Classification (`classify_rpc_error`):** Inspects `alloy::contract::Error`, `alloy::transports::RpcError<TransportErrorKind>`, `serde_json::Error`, and `std::io::Error` downcasts into `EvmExecutionRevert`, `RateLimited`, `ServerFailure`, `NetworkTimeoutOrConnection`, `MalformedResponse`, and `Unknown` (retrying unknown errors with explicit `error_class = Unknown` and never retrying `EvmExecutionRevert`).
    - **Full Checkpoint Configuration Fingerprint (`CollectionConfigSnapshot`):** Added `route_generation_version`, `chain_id`, token/vault/factory/router/quoter addresses, fee tiers, tick spacings, stable flags, loan schedules, reserve thresholds, and `config_fingerprint` (`keccak256`), rejecting incompatible checkpoint resumes.
    - **Tests:** Updated `test_checkpoint_save_and_resume_roundtrip`, `test_retry_classification_deterministic_vs_transient`, and `test_quote_coverage_report_accounting`.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `157` tests passed, `0` failed.
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51965729145` on commit `e206cbf7da485c341407c7012b1f606a2eac9d99`: both `Rust Test Suite` (ID `160668925090`) and `Foundry Test Suite` (ID `160668925407`) passed (`conclusion: success`).
- **Safety State & Scope Note:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting. No larger dataset was collected in this targeted hardening phase; completeness applies within the declared WETH/USDC Base collection universe.

---

## Step 108: Phase 0.8.0.1.3 — `SkippedDependency` Quote Coverage, Intra-Pool Impact Tests, Typed Alloy RPC Diagnostics, & Checkpoint Versioning (`46ee2c3`)
- **Objective:** Close the remaining semantic and edge-case items from the Phase 0.8.0.1.2 review before running a longer Base Mainnet historical collection.
- **Changes Implemented:**
  - `crates/shared/src/historical_replay.rs`:
    - **Fee-Inclusive Executable-Quote Documentation:** Documented `select_execution_block_usdc_eth_reference_price`, `ReferencePriceEvidence.method` (`MedianFeeInclusiveExecutableQuotes(...)`), `CostProvenanceSummary.estimated_cost_components`, and `ResearchSummary.limitations` to state explicitly that USDC/ETH cost conversion uses a median of fee-inclusive executable DEX quotes (including pool fees and trade-size effects), not an independent neutral market oracle.
    - **Multi-Size Intra-Pool Impact Tests:** Added `test_usdc_reference_price_intra_pool_impact_bounds` with multiple input sizes per pool (`0.01` and `0.05` WETH), verifying acceptance at `199 bps` and pool exclusion/rejection at `204 bps` (`> 200 bps`).
  - `bot/src/bin/phase_0_8_research.rs`:
    - **`SkippedDependency` Quote-Coverage Separation:** Added `QuoteLegOutcome::SkippedDependency`, `skipped_dependency_quotes`, `attempted_quote_evaluations`, `quote_attempt_success_rate`, `total_route_leg_completion_rate`, `quote_attempts_complete`, and `all_route_legs_evaluated` so Leg 2 skips caused by Leg 1 failures are never conflated with missing or failed quotes.
    - **Structured Alloy RPC Diagnostics (`RpcErrorDetails`):** Preserves raw `json_rpc_code`, `http_status`, `message`, and `RpcErrorClass`. Ambiguous `-32000..-32099` provider errors remain explicitly `Unknown` (even if the message mentions `"revert"`). Added tests constructing actual `alloy::transports::RpcError` (`ErrorResp`, `DeserError`, `HttpError`, `TransportErrorKind::custom(io::Error)`).
    - **Checkpoint Versioning Safeguard:** Added release-controlled constants `CHECKPOINT_SCHEMA_VERSION`, `ROUTE_GENERATION_VERSION`, and `QUOTE_COLLECTION_POLICY_VERSION` to `CollectionConfigSnapshot` and its `keccak256` `config_fingerprint`, with regression tests proving any version change invalidates incompatible resume.
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `158` tests passed, `0` failed.
  - `cargo build --release --workspace --locked --offline`: exited `0`.
  - GitHub Actions CI run `51967876033` on commit `46ee2c37b6575817a1e322803cd4f9b69a609888`: both `Rust Test Suite` (ID `160675752713`) and `Foundry Test Suite` (ID `160675753169`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 109: Phase 0.8.0.1.3.1 — Ambiguous `-32000` Provider-Error Classification Fix (`fa235f3`)
- **Objective:** Eliminate the edge case where a provider-specific JSON-RPC error (`code: -32000`) with `"execution reverted"` in its message was classified as `EvmExecutionRevert` instead of `Unknown`.
- **Changes Implemented:**
  - `bot/src/bin/phase_0_8_research.rs`:
    - Updated `classify_rpc_error_payload()` so `EvmExecutionRevert` is assigned only for standard JSON-RPC `code == 3`; ambiguous provider-specific codes (including `-32000`) remain `RpcErrorClass::Unknown` even when `message` contains `"execution reverted"`, preserving `json_rpc_code` and `message` in `RpcErrorDetails`.
    - Updated the fallback string classifier in `classify_rpc_error_details()` so wrapped errors mentioning a `-320xx` provider code are never reclassified as `EvmExecutionRevert`.
    - Marked `classify_rpc_error` `#[cfg(test)]` (removing the dead-code compiler warning).
    - Added regression tests in `test_retry_classification_deterministic_vs_transient`:
      - Exact `code: -32000` + `"execution reverted"` -> `RpcErrorClass::Unknown` (`json_rpc_code: Some(-32000)`), and follows the bounded retry path (`2` attempts).
      - Positive control `code: 3` + `"execution reverted"` -> `RpcErrorClass::EvmExecutionRevert`, NOT retried (`1` attempt).
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `158` tests passed, `0` failed.
  - `cargo build --release --workspace --locked --offline`: exited `0` (zero warnings).
  - GitHub Actions CI run `51969278846` on commit `fa235f3565d505f65f401d7b6bf4d2bd7a22e870`: both `Rust Test Suite` (ID `160680204434`) and `Foundry Test Suite` (ID `160680204792`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 110: Phase 0.8.0.1.3.1 Final Closure — Typed Code `3` Only for `EvmExecutionRevert` (`e5414a0`)
- **Objective:** Enforce strict evidence-based RPC error classification so only a typed JSON-RPC error with `code == 3` produces `EvmExecutionRevert`, while untyped string errors remain `Unknown`.
- **Changes Implemented:**
  - `bot/src/bin/phase_0_8_research.rs`:
    - Removed the fallback string-matching path in `classify_rpc_error_details()` so errors without a typed JSON-RPC / transport / IO cause always classify as `RpcErrorClass::Unknown` (even if the string contains `"execution reverted"` or `"getAmountsOut failed"`).
    - **Typed deterministic reverts vs unclassified string errors:** Only a typed JSON-RPC `ErrorResp` (or JSON HTTP error body) with `code == 3` classifies as `EvmExecutionRevert` and skips retries; untyped string errors and ambiguous provider codes (`-32000`) remain `Unknown` and follow the bounded retry path.
    - Updated `test_retry_classification_deterministic_vs_transient`: retained the `code == 3` no-retry positive control (`1` attempt) and added tests proving untyped `"execution reverted"` and `"AerodromeV2 getAmountsOut failed"` classify as `Unknown` and follow bounded retries (`2` attempts).
- **Verification:**
  - `cargo fmt --all -- --check`: passed (`0` exit code).
  - `cargo test --workspace --locked --offline`: `158` tests passed, `0` failed.
  - `cargo build --release --workspace --locked --offline`: exited `0` (zero warnings).
  - GitHub Actions CI run `51970831759` on commit `e5414a0cb81394b4277b8f54025f7df5df55efa7`: both `Rust Test Suite` (ID `160685119397`) and `Foundry Test Suite` (ID `160685119757`) passed (`conclusion: success`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting.

---

## Step 111: Phase 0.8.0.2.1 — Extended Historical Base Mainnet Collection Design (`docs/PHASE_0_8_0_2_1_COLLECTION_DESIGN.md`)
- **Objective:** Produce an auditable design and implementation plan for a 30-day contiguous Base Mainnet historical collection without repeating the `task-4433` sequential RPC bottleneck (~17 min/block).
- **Verified Findings:**
  - **Codebase Gap:** `quote_v2_constant_product_out()` in `crates/shared/src/historical_replay.rs` only supports `UniswapV2`; `AerodromeV2`, `UniswapV3`, and `AerodromeCL` currently lack local swap prefilter math in `crates/shared/`, and `quote_leg_at_block()` in `crates/shared/src/opportunity_verifier.rs` issues 3 `eth_call`s per quote (`factory()`, `getPool()`, and `quoteExactInputSingle()`).
  - **PublicNode Capability Probe (`https://base-rpc.publicnode.com`):** Verified 2-call JSON-RPC batching (`[eth_chainId, eth_blockNumber]` returned 2 responses) and 30-day historical depth at `head - 1_296_000` (`74256061`: `eth_getBlockByNumber` and historical `eth_call` succeeded).
- **Deliverable:** Created `docs/PHASE_0_8_0_2_1_COLLECTION_DESIGN.md` covering dynamic 30-day range resolution, Stage A/B separation (contiguous market-state vs prefiltered exact-block RPC quote verification), JSON-RPC batching + bounded concurrency (`4–8`) + backpressure, request-volume estimates (~1.3M headers, ~1.3k–2.6k `getLogs`, `K` candidate-block quotes), checkpoint/manifest specs, failure-mode recovery, and a staged 0.8.0.2.2 plan.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, no extended collection started.

---

### Step 112 — Phase 0.8.0.2.2: Local Quoting Parity, JSON-RPC Batching, Identity Cache, and 500-Block Smoke Benchmark
- **Code Commit:** `b3de95c`
- **CI Run:** `51986920395` (`Rust Test Suite`: passed in 1m21s, `Foundry Test Suite`: passed in 26s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `165` passed, `0` failed, `0` ignored (including 69 tests in `shared`, 43 in `monitor`, 22 in `cryp-arb-bot`, 15 in `mev_evidence`).
  - `cargo build --release --workspace --locked --offline`: passed.
- **Implemented Modules & Changes:**
  - `crates/shared/src/local_quoter.rs`: Added `quote_pool_local`, `quote_aerodrome_v2_out` (volatile `x*y=k` and stable `x^3*y + y^3*x = k` curves), `quote_cl_exact_input_single` (Uniswap V3 & Aerodrome Slipstream CL multi-tick swap simulator with `TickMath` constants and fail-closed `TickMapCompleteness` / loaded tick-window boundary checks), and the RPC parity validation harness (`LocalQuoteParityReport`, `compare_local_vs_rpc_quote`, `validate_local_quote_against_rpc`).
  - `crates/shared/src/rpc_batch.rs`: Added `DeploymentIdentityCache` (keyed by `(chain_id, factory, router_or_quoter, pool, token0, token1, protocol, fee_or_tick_spacing, stable)` with fail-closed verification and zero historical state caching), `correlate_batch_responses` (deterministic handling of reordered, missing, duplicate, and partial-error JSON-RPC batch responses), `AdaptiveBatchScheduler` (bounded concurrency + adaptive pacing), and `BatchBenchmarkStats`.
  - `bot/src/bin/phase_0_8_research.rs`: Added `--smoke-benchmark` and `--benchmark-out` integrating Stage A (batched headers + `<=10`-address chunked `eth_getLogs` + parent-hash continuity), Stage B (local prefilter evaluation + RPC verification), live exact-block parity validation, and JSON-RPC batch-size benchmarking (`10, 20, 50, 100`).
- **500-Block Base Mainnet Smoke Benchmark (`reports/phase_0_8_0_2_2_smoke_benchmark.json`):**
  - **Range:** Blocks `75586649..=75587149` (`501` blocks, `chain_id: 8453`, RPC: `https://base-mainnet.public.blastapi.io`).
  - **Deployment Identity Cache:** `12` validated WETH/USDC pools (`misses: 12`, `hits: 12`, `entries: 12` across 2 passes).
  - **Live Exact-Block Parity (block `75586649`, 24 legs across 12 pools):** `21 / 24` exact-wei matches (`abs_diff_wei = 0`), `0` skipped for incomplete ticks, `parity_max_diff_bps_x100 = 16` (`0.16 bps`, with the 3 non-exact Aerodrome CL legs differing by `839991771` wei / `0.00 bps`, `5` raw units / `0.16 bps` across 2 ticks, and `1729` wei / `0.00 bps` across 16 ticks).
  - **JSON-RPC Batch Benchmarks (`eth_getBlockByNumber`):** `batch_size=10` -> `273 ms` (`28,766` B), `20` -> `320 ms` (`54,015` B), `50` -> `346 ms` (`135,493` B), `100` -> `443 ms` (`270,831` B); `0` failures across all batches.
  - **Stage A:** `26` header batches (`501` headers verified, `continuity_ok: true`), `102` `eth_getLogs` calls (`116` logs), `121,554 ms` wall time.
  - **Stage B:** `132` directional routes, `52,800` local evaluations in `2,074 ms` (`25,458 evals/sec`), `0` positive-gross candidates.
  - **Public RPC Rate-Limit Observations:** `https://base-rpc.publicnode.com` empirically enforced `-32007` (`25/second request limit reached`) and `-32011` (`request limit reached` rolling IP/log quota); `https://base-mainnet.public.blastapi.io` enforced a `10`-block maximum range on `eth_getLogs` (`-32600`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, no extended 30-day collection started.

---

### Step 113 — Phase 0.8.0.2.2.1: CL Word-Boundary Parity, Stage A State Reconstruction Validation, Separate Stage B Historical/CPU Metrics, and Multi-Batch Benchmarks
- **Code Commit:** `905c7f6`
- **CI Run:** `51989983314` (`Rust Test Suite`: passed in 1m27s, `Foundry Test Suite`: passed in 21s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `166` passed, `0` failed, `0` ignored (`70` in `shared`, including `test_cl_uninitialized_word_boundary_exact_wei_parity_regression`).
  - `cargo build --release --workspace --locked --offline`: passed.
- **Root-Cause Fix for Aerodrome CL Parity (`crates/shared/src/local_quoter.rs`):**
  - Identified that `quote_cl_exact_input_single` skipped intermediate uninitialized `TickBitmap` word boundaries (`256 * tick_spacing`), omitting the per-step `amountIn` / `feeAmount` rounding that `CLPool.swap()` / `TickBitmap.nextInitializedTickWithinOneWord()` performs at each word boundary.
  - Updated `quote_cl_exact_input_single` to step one `TickBitmap` word at a time and added `test_cl_uninitialized_word_boundary_exact_wei_parity_regression` covering the exact `0xdbc699...` block `75586649` case (`62,445,640,276,800,013` wei).
  - Live parity at block `75593724` across all `12` validated WETH/USDC pools (`24` directional legs): **`24 / 24` exact-wei matches** (`parity_max_diff_bps_x100: 0`).
- **Stage A State Reconstruction & Exact-Block RPC Validation (`bot/src/bin/phase_0_8_research.rs`, `reports/phase_0_8_0_2_2_smoke_benchmark.json`):**
  - Decoded `136` `Swap`/`Sync`/`Mint`/`Burn` events from `154` logs (`100` `eth_getLogs` calls), ordered canonically by `(block_number, tx_index, log_index)`, and reconstructed `500` distinct block states (`75593725..=75594224`, `stage_a_state_reconstruction_ok: true`).
  - Validated reconstructed states against `fetch_pool_state_at_block` + `compare_pool_states` across all 4 protocol families (`UniswapV2`, `AerodromeV2`, `UniswapV3`, `AerodromeCL`) at midpoint (`75593974`) and end (`75594224`): **`8 / 8` matched (`0` mismatches)**.
- **Separated Stage B Historical Evaluation vs Repeated-State CPU Microbenchmark:**
  - `stage_b_historical_weth_borrow`: `500` distinct reconstructed blocks × `132` routes × `4` WETH loan sizes = `264,000` evaluations (`8` positive-gross candidates, `263,992` rejected, `0` incomplete skips, `12,262 ms`).
  - `stage_b_historical_usdc_borrow`: `500` distinct reconstructed blocks × `132` routes × `4` USDC loan sizes = `264,000` evaluations (`8` positive-gross candidates, `263,992` rejected, `0` incomplete skips, `12,662 ms`).
  - `stage_b_rpc_verified_candidates`: `10 / 10` sampled positive-gross historical candidates verified via `quote_leg_at_block` (`0` `SkippedDependency`).
  - `cpu_microbenchmark_repeated_state` (explicitly separate, not historical replay): `132` routes × `4` sizes × `100` passes = `52,800` evaluations in `2,503 ms` (`21,094 evals/sec`).
- **Multi-Batch JSON-RPC Benchmarks (`eth_getBlockByNumber`, `base-mainnet.public.blastapi.io`):**
  - `batch_size=10` (`10` batches, `100` reqs): `p50=568 ms`, `p95=794 ms`, `p99=794 ms`, `10 rps`, `0` errors.
  - `batch_size=20` (`10` batches, `200` reqs): `p50=655 ms`, `p95=849 ms`, `p99=849 ms`, `15 rps`, `0` errors.
  - `batch_size=50` (`6` batches, `300` reqs): `p50=710 ms`, `p95=760 ms`, `p99=760 ms`, `21 rps`, `0` errors.
  - `batch_size=100` (`5` batches, `500` reqs): `p50=742 ms`, `p95=799 ms`, `p99=799 ms`, `26 rps`, `0` errors.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection not started pending review.

---

### Step 114 — Phase 0.8.0.2.2.2: Verification Semantics, Strict Log Ordering, Both-Direction RPC Candidate Parity, and 20-Batch Nearest-Rank Percentiles
- **Code Commit:** `685e505`
- **CI Run:** `52075372098` (`Rust Test Suite`: passed in 1m9s, `Foundry Test Suite`: passed in 25s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `169` passed, `0` failed, `0` ignored (`71` in `shared`, including `test_batch_percentile_nearest_rank_and_sample_gating`; new tests `test_canonical_log_ordering_rejects_missing_indices` and `test_evaluate_rpc_candidate_parity_distinguishes_exact_mismatch_and_failures` in `phase_0_8_research`).
  - `cargo build --release --locked --offline --bin phase_0_8_research`: passed.
- **Implemented Fixes:**
  - `crates/shared/src/rpc_batch.rs`: Changed `BatchBenchmarkStats::percentile_ms` to nearest-rank ceiling indexing and added `checked_percentile_ms(pct, min_samples)` returning `Option<u64>` (gating `p95`/`p99` on `sample_count >= 20`).
  - `bot/src/bin/phase_0_8_research.rs`:
    - Replaced `unwrap_or(0)` log-index sorting with fail-closed `extract_log_order_key` and `sort_logs_canonical` in both the main historical collector and Stage A smoke benchmark.
    - Added `StageBRpcCandidateCheck` and `evaluate_rpc_candidate_parity` comparing both `rpc_leg1_out` vs `local_leg1_out` and `rpc_leg2_out` vs `local_leg2_out` plus `rpc_leg2_out > loan_amount_wei`, reporting `EXACT_MATCH_POSITIVE_GROSS`, `EXACT_MATCH_NOT_POSITIVE_GROSS`, `QUOTE_MISMATCH`, `LEG1_RPC_FAILED_SKIPPED_DEPENDENCY`, and `LEG2_RPC_FAILED` separately.
    - Sampled candidates separately from both `WETH` (up to 5) and `USDC` (up to 5) borrowing directions.
    - Updated `BatchBenchmarkSummary` with `sample_count`, `min_ms`, `median_ms`, `p95_ms: Option<u64>`, `p99_ms: Option<u64>`, `max_ms`, and increased benchmark runs to `20` batches at each batch size (`10, 20, 50, 100`).
- **500-Block Base Mainnet Smoke Benchmark (`reports/phase_0_8_0_2_2_smoke_benchmark.json`, `75828272..=75828772`, `https://base-mainnet.public.blastapi.io`):**
  - **Baseline Parity (block `75828272`, 24 legs):** `24 / 24` exact-wei matches (`parity_max_diff_bps_x100: 0`).
  - **Stage A:** `500` blocks reconstructed (`54` decoded events, `stage_a_state_reconstruction_ok: true`), `8 / 8` spot-check validations matched (`0` mismatches).
  - **Stage B RPC Candidate Parity (7 sampled candidates across both WETH and USDC directions):**
    - `stage_b_rpc_exact_matches: 5` (all `0xcdac0d...` and `0xb4cb80...` candidates).
    - `stage_b_rpc_mismatches: 2` (both on `AerodromeCL` `0xb2cc22...` at blocks `75828445` and `75828573`, ~`0.31 bps` lower on-chain — consistent with dynamic fee drift after baseline block `75828272`; the `75828573` mismatch flipped `rpc_positive_gross` to `false`: `9,999,818,339,062,514 < 10,000,000,000,000,000`).
    - `stage_b_rpc_positive_gross_confirmed: 6`, `stage_b_rpc_failures: 0`, `stage_b_rpc_skipped_dependency: 0`.
  - **20-Batch JSON-RPC Benchmarks (`3,600` total requests, `0` partial failures, `0` rate-limit errors):**
    - `batch_size=10` (`20` batches, `200` reqs): `min=343`, `median=363`, `p95=466`, `p99=573`, `max=573 ms`, `14 rps`.
    - `batch_size=20` (`20` batches, `400` reqs): `min=338`, `median=354`, `p95=365`, `p99=592`, `max=592 ms`, `20 rps`.
    - `batch_size=50` (`20` batches, `1,000` reqs): `min=365`, `median=397`, `p95=598`, `p99=638`, `max=638 ms`, `25 rps`.
    - `batch_size=100` (`20` batches, `2,000` reqs): `min=389`, `median=430`, `p95=540`, `p99=550`, `max=550 ms`, `28 rps`.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection not started pending review.

---

### Step 115 — Phase 0.8.0.2.2.3: Historical Dynamic Fee Reconstruction, Duplicate Log-Key Rejection, and Quote Parity
- **Code Commit:** `9a2eaa0`
- **CI Run:** `52077481769` (`Rust Test Suite`: passed in 1m33s, `Foundry Test Suite`: passed in 25s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `169` passed, `0` failed, `0` ignored.
  - `cargo build --release --locked --offline --bin phase_0_8_research`: passed.
- **Root-Cause Proof on Previous Mismatches (`0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59`):**
  - Queried `pool.fee()` (`0xddca3f43`) directly on Base Mainnet (`https://base-mainnet.public.blastapi.io`):
    - Block `75828272` (baseline): `fee = 115` (`0x73`, `1.15 bps`).
    - Block `75828445`: `fee = 146` (`0x92`, `1.46 bps`, `+31` pips) -> `local_out = 10,000,075,811,725,642 == rpc_out` (`diff = 0`).
    - Block `75828573`: `fee = 146` (`0x92`, `1.46 bps`, `+31` pips) -> `local_out = 9,999,818,339,062,514 == rpc_out` (`diff = 0`).
- **Implemented Fixes (`bot/src/bin/phase_0_8_research.rs`):**
  - `sort_logs_canonical`: Now rejects duplicate `(block_number, transaction_index, log_index)` keys (covered by `test_canonical_log_ordering_rejects_missing_indices`).
  - Batch-fetches per-block historical dynamic fees (`AerodromeCL.fee()`, `AerodromeV2` `factory.getFee(pool, stable)`) across all reconstructed blocks (`(from_block + 1)..=to_block`) using `BatchRequest` in chunks of 100.
  - Fails closed when a block-pool dynamic fee lookup is unavailable (`incomplete_tick_or_unavailable_skips`) rather than silently reusing the baseline fee.
  - Reports `stage_a_dynamic_fee_lookups`, `stage_a_dynamic_fee_changes_detected`, and `stage_a_dynamic_fee_unavailable`, keeping baseline parity strictly separate from historical candidate parity.
- **500-Block Base Mainnet Smoke Benchmark (`reports/phase_0_8_0_2_2_smoke_benchmark.json`, `75834481..=75834981`, `https://base-mainnet.public.blastapi.io`):**
  - **Baseline Parity (block `75834481`, 24 legs):** `24 / 24` exact-wei matches (`parity_max_diff_bps_x100: 0`).
  - **Stage A:** `500` blocks reconstructed (`119` decoded events, `stage_a_state_reconstruction_ok: true`), `8 / 8` spot-check validations matched (`0` mismatches).
  - **Dynamic Fee Reconstruction (honest coverage disclosure):** `stage_a_dynamic_fee_lookups: 3,500` (`500` blocks × `7` dynamic-fee pools), `stage_a_dynamic_fee_changes_detected: 157`, `stage_a_dynamic_fee_unavailable: 2,313` (unretried 100-call `eth_call` batches hit transient/rate-limit errors; Stage B failed closed with `incomplete_tick_or_unavailable_skips: 157,264` in each direction rather than reusing baseline fees).
  - **Stage B Historical RPC Candidate Parity (10 sampled candidates across both WETH and USDC directions, including `AerodromeCL` `0xb2cc22...` at block `75834815`):**
    - `stage_b_rpc_exact_matches: 10`, `stage_b_rpc_mismatches: 0`, `stage_b_rpc_positive_gross_confirmed: 10`, `stage_b_rpc_failures: 0`, `stage_b_rpc_skipped_dependency: 0`.
  - **20-Batch JSON-RPC Benchmarks (`3,600` total requests, `0` partial failures, `0` rate-limit errors):**
    - `batch_size=10` (`20` batches): `p95=461`, `p99=480 ms`, `14 rps`.
    - `batch_size=20` (`20` batches): `p95=396`, `p99=417 ms`, `20 rps`.
    - `batch_size=50` (`20` batches): `p95=549`, `p99=570 ms`, `25 rps`.
    - `batch_size=100` (`20` batches): `p95=467`, `p99=493 ms`, `29 rps`.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains blocked pending bounded retry/pacing on dynamic-fee batches and reviewer sign-off.

---

### Step 116 — Phase 0.8.0.2.2.4: Adaptive Dynamic-Fee Retries, 99% Coverage Gate, Strict `stable` Check, Stratified Parity, and Fee-Flip Regression Test
- **Code Commit:** `ef08842`
- **CI Run:** `52079260070` (`Rust Test Suite`: passed in 1m38s, `Foundry Test Suite`: passed in 22s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `173` passed, `0` failed, `0` ignored (`72` in `shared`, including `test_dynamic_fee_change_flips_gross_profitability_regression`; new tests in `phase_0_8_research`: `test_dynamic_fee_target_rejects_missing_aero_v2_stable_flag`, `test_parse_fee_hex_response_and_coverage_gate`, `test_select_stratified_candidates_covers_terciles_and_directions`).
  - `cargo build --release --locked --offline --bin phase_0_8_research`: passed.
- **Implemented Improvements:**
  - `crates/shared/src/local_quoter.rs`: Added `test_dynamic_fee_change_flips_gross_profitability_regression` using the exact block `75828573` state of `AerodromeCL` `0xb2cc22...` (proving `fee=115` yields `> loan` false positive while `fee=146` yields exact RPC output `9,999,818,339,062,514 < loan`).
  - `bot/src/bin/phase_0_8_research.rs`:
    - Added `build_dynamic_fee_target` rejecting missing `AerodromeV2` `stable` flags (also fixed `resolve_exact_pool_fee`).
    - Added `parse_fee_hex_response` rejecting empty, non-hex, missing-`0x`, or overflowing fee responses.
    - Added adaptive-batch dynamic-fee retry loop (`50 -> 25 -> 10 -> 1` with backoff and per-item retry on partial failures) and `DynamicFeeFailureBreakdown` (`batch_level_failures`, `individual_rpc_errors`, `malformed_return_data`, `timeouts`).
    - Added `compute_fee_coverage_bps` enforcing `>= 99%` (`9900` bps) historical fee coverage (`stage_a_dynamic_fee_complete`).
    - Added `select_stratified_candidates` (early/middle/late terciles, both borrow directions, distinct pools, near-boundary gross margins) and `StageBParityCoverage` (`by_protocol`, `by_pool`, `by_borrow_direction`, `by_block_tercile`).
- **500-Block Base Mainnet Smoke Benchmark (`reports/phase_0_8_0_2_2_smoke_benchmark.json`, `75839172..=75839672`, `https://base-mainnet.public.blastapi.io`):**
  - **Baseline Parity (block `75839172`, 24 legs):** `24 / 24` exact-wei matches (`parity_max_diff_bps_x100: 0`).
  - **Stage A:** `500` blocks reconstructed (`130` decoded events from `175` logs, `stage_a_state_reconstruction_ok: true`), `8 / 8` spot-check validations matched (`0` mismatches).
  - **Dynamic Fee Reconstruction:** `3,500 / 3,500` succeeded (`stage_a_dynamic_fee_coverage_bps: 10000`, `stage_a_dynamic_fee_complete: true`, `stage_a_dynamic_fee_unavailable: 0`, `stage_a_dynamic_fee_changes_detected: 467`); `1,449` transient individual RPC errors on `batch_size=50` were automatically retried and fully recovered at `batch_size=25`.
  - **Stage B Distinct-Block Historical Evaluation:** `264,000 / 264,000` `WETH` + `264,000 / 264,000` `USDC` = `528,000 / 528,000` (`100.00%`) completed with `0` skips and `0` positive-gross candidates in this 500-block window.
  - **20-Batch JSON-RPC Benchmarks (`3,600` total requests, `0` partial failures, `0` rate-limit errors):**
    - `batch_size=10` (`20` batches): `p95=384`, `p99=386 ms`, `14 rps`.
    - `batch_size=20` (`20` batches): `p95=404`, `p99=425 ms`, `20 rps`.
    - `batch_size=50` (`20` batches): `p95=436`, `p99=450 ms`, `26 rps`.
    - `batch_size=100` (`20` batches): `p95=536`, `p99=602 ms`, `28 rps`.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection awaits reviewer authorization.

---

### Step 117 — Phase 0.8.0.2.2.5: Enforced 99% Coverage Gate, Adaptive Retry Tests, Loan-Boundary Tests, and Predetermined Historical Parity Validation
- **Code Commit:** `40745d3`
- **CI Run:** `52081400622` (`Rust Test Suite`: passed in 1m36s, `Foundry Test Suite`: passed in 22s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `176` passed, `0` failed, `0` ignored.
  - `cargo build --release --locked --offline --bin phase_0_8_research`: passed (3 harmless `dead_code` warnings on test-only adaptive-retry helper items).
- **Implemented Improvements (`bot/src/bin/phase_0_8_research.rs`):**
  - Added `compute_historical_evaluation_status` enforcing `BLOCKED_INCOMPLETE_FEE_COVERAGE` when `< 99%`, `FAILED_PARITY_OR_STATE_MISMATCH` on any state/parity mismatch, `NOT_VALIDATED_EMPTY_PARITY_SAMPLE` when parity sample is empty, and `VALIDATED_COMPLETE` otherwise.
  - Added `historical_evaluation_status` to `SmokeBenchmarkReport`.
  - Added `FeeItemFetchOutcome`, `FeeBatchFetchOutcome`, and `run_adaptive_fee_retry_rounds` with unit test coverage for batch failure, partial batch failure / individual RPC error, malformed response, timeout, and recovery.
  - Expanded Stage A state validation to 4 checkpoints (`75844517`, `75844667`, `75844817`, `75844917`) across all 4 protocol families (`16` exact-block checks).
  - Added 24 predetermined historical quote-parity checks (`3` terciles × `4` protocol families × `2` directions, using historical per-block fees, independent of candidate profitability), populating `stage_b_parity_coverage`.
  - Added unit tests: `test_enforced_coverage_gate_and_status_classification`, `test_adaptive_fee_retry_recovers_batch_partial_malformed_and_timeout_failures`, and `test_candidate_parity_both_sides_of_loan_boundary`.
- **500-Block Base Mainnet Smoke Benchmark (`reports/phase_0_8_0_2_2_smoke_benchmark.json`, `75844417..=75844917`, `https://base-mainnet.public.blastapi.io`):**
  - **`historical_evaluation_status`:** `VALIDATED_COMPLETE`.
  - **Baseline Parity (block `75844417`, 24 legs):** `24 / 24` exact-wei matches (`parity_max_diff_bps_x100: 0`).
  - **Stage A:** `500` blocks reconstructed (`93` decoded events from `126` logs, `100` `eth_getLogs` calls, `501` verified headers, `stage_a_continuity_ok: true`, `stage_a_state_reconstruction_ok: true`), `16 / 16` state validation matches (`0` mismatches).
  - **Dynamic Fee Reconstruction:** `3,500 / 3,500` succeeded (`stage_a_dynamic_fee_coverage_bps: 10000`, `stage_a_dynamic_fee_complete: true`, `stage_a_dynamic_fee_unavailable: 0`, `stage_a_dynamic_fee_changes_detected: 487`); `1,428` individual RPC errors (`0` batch-level failures, `0` malformed return data, `0` timeouts) were automatically retried and recovered.
  - **Stage B Distinct-Block Historical Evaluation:** `264,000 / 264,000` `WETH` + `264,000 / 264,000` `USDC` = `528,000 / 528,000` (`100.00%`) completed with `0` skips and `0` positive-gross candidates in this 500-block window.
  - **Predetermined Historical Parity (independent of profitability):** `24 / 24` exact-wei matches (`0` mismatches, `0` RPC failures, `0` skipped dependencies).
    - `by_protocol`: `AerodromeCL: 6/6`, `AerodromeV2: 6/6`, `UniswapV2: 6/6`, `UniswapV3: 6/6`.
    - `by_pool`: `0x88a43b...: 6/6`, `0xb4cb80...: 6/6`, `0xcdac0d...: 6/6`, `0xdbc699...: 6/6`.
    - `by_borrow_direction`: `USDC->WETH: 12/12`, `WETH->USDC: 12/12`.
    - `by_block_tercile`: `early: 8/8`, `middle: 8/8`, `late: 8/8`.
  - **20-Batch JSON-RPC Benchmarks (`3,600` total requests, `0` partial failures, `0` rate-limit errors):**
    - `batch_size=10` (`20` batches): `p95=435`, `p99=519 ms`, `14 rps`.
    - `batch_size=20` (`20` batches): `p95=417`, `p99=484 ms`, `19 rps`.
    - `batch_size=50` (`20` batches): `p95=580`, `p99=666 ms`, `25 rps`.
    - `batch_size=100` (`20` batches): `p95=668`, `p99=679 ms`, `27 rps`.
  - **Repeated-State CPU Microbenchmark (not historical replay):** `52,800` evaluations in `2,339 ms` (`22,573 evals/sec`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection awaits reviewer authorization.

---

### Step 118 — Phase 0.8.0.2.2.5.1: Strengthened Validation Status Gate, Production-Wired Adaptive Retry Helper, and Stage B Execution Gate
- **Code Commit:** `1b14779`
- **CI Run:** `52085267773` (`Rust Test Suite`: passed in 1m38s, `Foundry Test Suite`: passed in 24s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `176` passed, `0` failed, `0` ignored.
  - `cargo build --release --locked --offline --bin phase_0_8_research`: passed with **zero dead-code warnings** and zero compiler warnings on the crate.
- **Implemented Corrections (`bot/src/bin/phase_0_8_research.rs`):**
  - Added `EXPECTED_STAGE_A_STATE_CHECKS = 16`, `EXPECTED_PREDETERMINED_PARITY_CHECKS = 24`, and `HistoricalEvaluationGateInput`.
  - Updated `compute_historical_evaluation_status()` to fail closed in order:
    1. `!header_continuity_ok || !state_reconstruction_ok || blocks_reconstructed != expected_blocks` → `BLOCKED_INCOMPLETE_RECONSTRUCTION`.
    2. `!fee_complete` → `BLOCKED_INCOMPLETE_FEE_COVERAGE`.
    3. `state_mismatches > 0 || parity_mismatches > 0 || parity_rpc_failures > 0 || parity_skipped_dependency > 0` → `FAILED_PARITY_OR_STATE_MISMATCH`.
    4. `predetermined_parity_checked == 0` → `NOT_VALIDATED_EMPTY_PARITY_SAMPLE`.
    5. `state_checks_total != 16 || predetermined_parity_checked != 24` → `NOT_VALIDATED_INCOMPLETE_VALIDATION_SAMPLE`.
    6. Otherwise → `VALIDATED_COMPLETE`.
  - Refactored `run_adaptive_fee_retry_rounds()` to `async` taking owned `Vec<T>` chunks, wired the **production** dynamic-fee retry loop directly through it (removing dead code), and added incomplete batch response cardinality handling (missing items counted under `individual_rpc_errors` and re-queued for retry).
  - Enforced a hard execution gate: when `!stage_a_dynamic_fee_complete`, Stage B historical evaluation is skipped for both borrow directions.
  - Expanded unit tests:
    - `test_enforced_coverage_gate_and_status_classification`: verifies sub-99% fee coverage, `header_continuity_ok == false`, `state_reconstruction_ok == false`, `499 / 500` reconstructed blocks, `0 / 24` parity checks, `1 / 24` parity checks, `15 / 16` state checks, state/parity mismatches, RPC failures, and skipped dependencies all cannot produce `VALIDATED_COMPLETE`.
    - `test_adaptive_fee_retry_recovers_batch_partial_malformed_timeout_and_short_response`: `#[tokio::test]` exercising the production `run_adaptive_fee_retry_rounds()` across batch error, malformed hex, RPC error, incomplete response cardinality (`1` of `2` returned), timeout, and full recovery.
- **Preserved Benchmark Evidence:** `reports/phase_0_8_0_2_2_smoke_benchmark.json` from `40745d3` (`75844417..=75844917`, `VALIDATED_COMPLETE`, `501` headers, `500` reconstructed blocks, `3,500 / 3,500` fees, `16 / 16` state checks, `24 / 24` predetermined parity checks) is preserved in git history without overwriting. Note: the reviewer requested rerunning the benchmark once convenient to confirm the stricter gate passes live as well.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection awaits reviewer authorization.

---

### Step 119 — Phase 0.8.0.2.2.5.1 Final Hardening & Fresh 500-Block Benchmark Under Strict Gate
- **Code Commit:** `4ee99c0`
- **CI Run:** `52088736510` (`Rust Test Suite`: passed in 1m20s, `Foundry Test Suite`: passed in 24s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `177` passed, `0` failed, `0` ignored.
  - `cargo build --release --locked --offline --bin phase_0_8_research`: passed.
- **Implemented Fix (`bot/src/bin/phase_0_8_research.rs`):**
  - Added fail-closed overlong-response rejection (`received > chunk.len()`) in `run_adaptive_fee_retry_rounds()` (increments `batch_level_failures` and re-queues the entire chunk).
  - Added `test_adaptive_fee_retry_rejects_overlong_batch_response_and_recovers` verifying a `3`-entry response for a `2`-item batch is rejected and recovered on retry (`batch_level_failures: 1`, `ok: [(10, 0x92), (20, 0x92)]`).
- **Fresh 500-Block Smoke Benchmark Under Strict Gate (`reports/phase_0_8_0_2_2_5_1_smoke_benchmark.json`, `75867624..=75868124`, `https://base-mainnet.public.blastapi.io`):**
  - **`historical_evaluation_status`:** `VALIDATED_COMPLETE` (earlier `40745d3` report `reports/phase_0_8_0_2_2_smoke_benchmark.json` preserved untouched).
  - **Baseline Parity (`75867624`):** `24 / 24` exact-wei matches.
  - **Stage A:** `501` headers verified (`stage_a_continuity_ok: true`), `100` `eth_getLogs` calls, `139` logs, `117` decoded events, `500` blocks reconstructed (`stage_a_state_reconstruction_ok: true`), `16 / 16` state validation matches (`0` mismatches).
  - **Dynamic Fee Reconstruction (production `run_adaptive_fee_retry_rounds()`):** `3,500 / 3,500` succeeded (`10000` bps, `stage_a_dynamic_fee_complete: true`, `476` fee changes detected); `1,698` individual RPC errors (`1,530 -> 168 -> 0` across `batch_size=50 -> 25 -> 10`) were retried and recovered with `0` batch failures, `0` malformed return data, and `0` timeouts.
  - **Stage B Historical Evaluation:** `264,000` `WETH` (`14` positive-gross candidates, `0` skips) + `264,000` `USDC` (`7` positive-gross candidates, `0` skips) = `528,000` completed (`0` skips).
  - **Predetermined Historical Parity (independent of profitability):** `24 / 24` exact-wei matches (`0` mismatches).
  - **Stratified Positive-Gross Candidate RPC Parity:** `7 / 7` exact-wei matches on both legs (`7` confirmed positive gross, `0` mismatches, `0` RPC failures, `0` skipped dependencies).
  - **20-Batch JSON-RPC Benchmarks (`3,600` requests, `0` partial failures, `0` rate-limit errors):**
    - `batch_size=10` (`200` reqs): `p95=404 ms`, `p99=806 ms`, `14 rps`.
    - `batch_size=20` (`400` reqs): `p95=375 ms`, `p99=381 ms`, `20 rps`.
    - `batch_size=50` (`1,000` reqs): `p95=452 ms`, `p99=609 ms`, `25 rps`.
    - `batch_size=100` (`2,000` reqs): `p95=689 ms`, `p99=706 ms`, `28 rps`.
  - **Repeated-State CPU Microbenchmark:** `52,800` evaluations in `2,494 ms` (`21,170 evals/s`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 120 — Phase 0.8.0.2.3: Complete 21-Candidate Cost Accounting & Exact-Block RPC Verification (`75867624..=75868124`)
- **Code Commit:** `bbc583c` (`--audit-candidates-out` full candidate audit mode, `unused_mut` cleanup, skips redundant 3,600-request header benchmark during audit runs)
- **CI Run:** `52095813680` (`Rust Test Suite`: passed in 1m10s, `Foundry Test Suite`: passed in 20s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `178` passed, `0` failed, `0` ignored (new test: `test_candidate_economics_accounting_weth_usdc_and_fail_closed`).
  - `cargo build --release --locked --offline --bin phase_0_8_research`: passed with zero warnings on the crate.
- **Full 21-Candidate Economics Audit (`reports/phase_0_8_0_2_3_candidate_economics.json`, `75867624..=75868124`, `https://base-mainnet.public.blastapi.io`):**
  - **Prior Artifacts Preserved:** Both `reports/phase_0_8_0_2_2_smoke_benchmark.json` (`40745d3`) and `reports/phase_0_8_0_2_2_5_1_smoke_benchmark.json` (`1719cfa`) remain untouched.
  - **Observation-Block Exact RPC Parity (both legs):** **`21 / 21`** exact-wei matches (`0` mismatches, `0` RPC failures).
  - **Observation-Block Cost-Adjusted Results (historical Balancer fee + historical `baseFeePerGas` + historical `GasPriceOracle.getL1Fee(452-byte synthetic calldata)` + assumed `300,000` gas + conservative `31.2%` tax when pre-tax net > 0):**
    - `obs_positive_net_at_0_gwei`: **`0 / 21`**
    - `obs_positive_net_at_0_001_gwei`: **`0 / 21`**
    - `obs_positive_net_at_0_01_gwei`: **`0 / 21`**
    - `obs_negative_net_at_0_001_gwei`: **`21 / 21`**
    - `obs_incomplete_cost_evidence`: **`0 / 21`**
  - **Next-Block Survival (`b + 1`, parent-hash continuity verified):**
    - `next_spread_survived_count`: **`14 / 21`** (all `14` still negative net after costs at `0.001 gwei`).
    - `next_spread_closed_count`: **`7 / 21`**.
    - `next_positive_net_at_0_001_gwei`: **`0 / 21`**.
    - `next_incomplete_cost_evidence`: **`0 / 21`**.
  - **Best Candidate Cost Breakdowns (still negative even at `0 gwei` priority fee):**
    - Best WETH (`idx=14`, block `75868096`, `0.05 WETH` loan): gross `1,224,054,526,163` wei, flash fee `0` wei, L2 base fee (`0 gwei`) `1,500,000,000,000` wei (`0.001 gwei`: `1,800,000,000,000` wei), L1 fee estimate `455,276,688` wei → pre-tax net at `0.001 gwei`: **`-576,400,750,525` wei** (`NEGATIVE_NET_AFTER_COSTS`).
    - Best USDC (`idx=15`, block `75868096`, `25 USDC` loan, `ref_rate_e6=1591801700`): gross `1,359` (`0.001359 USDC`), flash fee `0`, L2 base fee (`0 gwei`) `2,388` (`0.001 gwei`: `2,866`), L1 fee estimate `1` → pre-tax net at `0.001 gwei`: **`-1,508` (`-0.001508 USDC`, `NEGATIVE_NET_AFTER_COSTS`)**.
- **Preserved Research Limitations:**
  1. Limited pool universe: `12` validated pools and `132` directional routes; not the entire Base market.
  2. Limited state checkpoints: `16` state checks across four checkpoints and four representative protocol families.
  3. Limited predetermined parity: `24` checks across selected blocks, pools, directions, and input sizes.
  4. Candidate parity coverage: `21 / 21` positive-gross candidates in this 500-block window matched RPC on both legs at observation block.
  5. No realized execution evidence: scenario costs and next-block quotes do not establish transaction inclusion, ordering victory, or realized net profit.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 121 — Phase 0.8.0.2.4: Candidate Economics Calibration (Actual Calldata, Measured Priority Fees, Gas Sensitivity, Loan-Size Sweeps)
- **Code Commit:** `89ac725` (`bot/src/bin/candidate_economics_calibration.rs`, separate from this research-artifact commit)
- **CI Run:** `52102043698` (`Rust Test Suite`: passed in 1m30s, `Foundry Test Suite`: passed in 24s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `181` passed, `0` failed, `0` ignored (3 new tests in `candidate_economics_calibration`).
  - `cargo build --release --locked --offline --bin candidate_economics_calibration`: passed with zero warnings.
- **Calibration Report:** `reports/phase_0_8_0_2_4_candidate_economics_calibration.json` (all prior reports preserved untouched).
  - **Scope:** All `21` candidates from `reports/phase_0_8_0_2_3_candidate_economics.json` (`75867624..=75868124`, `3` unique verified pools, `12` unique observation blocks).
  - **Actual Encoded Calldata vs Synthetic `452`-Byte `0xaa` Payload:**
    - All `21` actual `IFlashArbExecutor::executeArbitrageMulti` calldatas are `452` bytes (`HISTORICALLY_RECONSTRUCTED_ACTUAL_ABI_ENCODING`), and their Base `GasPriceOracle.getL1Fee` estimates are **32%–75% higher** than the old synthetic `0xaa` payload due to lower OP-Stack FastLZ compressibility:
      - `idx=0` (WETH, `75867854`): actual `754,188,947` wei vs synthetic `441,764,616` wei (`+70.7%`).
      - `idx=1` (USDC, `75867854`): actual `772,665,752` wei vs synthetic `441,764,616` wei (`+74.9%`).
      - `idx=14` (WETH, `75868096`): actual `602,071,096` wei vs synthetic `455,276,688` wei (`+32.2%`).
  - **Measured Included-Transaction Priority Fees (`n=491` non-deposit txs across the `12` candidate blocks):**
    - `min=0`, `p10=1`, `p25=1,000,000` (`0.001 gwei`), **`p50=2,488,358` (`~0.00249 gwei`)**, `p75=15,625,001` (`~0.0156 gwei`), `p90=41,836,283` (`~0.0418 gwei`), `max=3,334,589,327` wei.
    - Note: Phase 0.8.0.2.3's `0.001 gwei` baseline equals the **p25**, which is *below* the observed median (`0.00249 gwei`).
  - **Comparable Direct-Router Tx Receipts:** `n=0` in the `12` candidate blocks (modern Base flow routes via Universal Router / aggregators rather than the 3 legacy direct routers; reported honestly as `None`).
  - **2D Gas (`150k..=450k`) × Priority-Fee (`0..=0.05 gwei`) Sensitivity (`21/21` complete evidence, `0` incomplete):**
    - `250k @ 0 gwei`: **`0 / 21` profitable**
    - `250k @ observed_p50 (~0.00249 gwei)`: **`0 / 21` profitable**
    - `300k @ 0.001 gwei`: **`0 / 21` profitable**
    - `200k @ 0 gwei`: **`1 / 21` profitable** (`idx=14`)
    - `150k @ 0 gwei`: **`8 / 21` profitable** (`idx=0, 2, 4, 6, 8, 14, 15, 16`)
    - **Breakeven gas units (best candidates):**
      - `idx=14` (`WETH`, `0.05`): `244,690` at `0 gwei` / `203,908` at `0.001 gwei`.
      - `idx=15` (`USDC`, `25`): `170,624` at `0 gwei` / `142,186` at `0.001 gwei`.
      - `idx=16` (`USDC`, `100`): `168,362` at `0 gwei` / `140,302` at `0.001 gwei`.
      - `idx=0` (`WETH`, `0.01`): `164,524` at `0 gwei` / `137,103` at `0.001 gwei`.
  - **Loan-Size Sweep (`32` exact on-chain re-quoted points across the `4` unique routes, no linearity assumption):**
    - Proves diminishing returns / slippage above small loans (e.g., `USDC` `75868096` peaks at `50 USDC` with gross `2,036` → `+45` = `+$0.000045` at `250k @ 0 gwei`, `-831` at `300k @ 0.001 gwei`; `100 USDC` falls to gross `1,341`; `>= 250 USDC` negative gross).
    - `sweep_profitable_at_250k_0_gwei`: `1 / 32`; `sweep_profitable_at_300k_0_001_gwei`: `0 / 32`.
  - **Overall Conclusion:** `SENSITIVE_TO_GAS_OR_CALLDATA_ASSUMPTIONS` (strictly because aggressive lower-bound `150k–200k @ 0 gwei` cells flip `8/21` candidates positive and `50 USDC` hits `+$0.000045` at `250k @ 0 gwei`). Under every realistic scenario (`>= 250k` gas or `>= observed p25/p50` priority fee), **`0 / 21` candidates are profitable**. Does NOT establish realizable profitability.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 122 — Phase 0.8.0.2.4.1: Exact Production Calldata, Signed-Tx L1 Fees & Isolated Anvil Historical Fork Gas Validation (`21/21`)
- **Code Commit:** `1edeefb` (`bot/src/bin/exact_execution_cost_validation.rs`, separate from this research-artifact commit)
- **CI Run:** `52105894835` (`Rust Test Suite`: passed in 1m23s, `Foundry Test Suite`: passed in 23s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --bin exact_execution_cost_validation --locked --offline`: `2 / 2` passed (`183` total workspace tests expected across all crates).
  - `cargo build --release --locked --offline --bin exact_execution_cost_validation`: passed with zero warnings.
  - Compiled `contracts/src/FlashArbExecutor.sol` via Solc `0.8.20` (`via_ir=true`, optimizer `200` runs) in an ASCII build directory (`%USERPROFILE%\.cryp_contracts_build`) to avoid Windows `solc.exe` Unicode path issues.
- **Validation Report:** `reports/phase_0_8_0_2_4_1_exact_execution_cost_validation.json` (all prior reports preserved untouched).
  - **Methodology:** Deployed the actual compiled `FlashArbExecutor.sol` bytecode and called `setApprovedRouter(router, true)` on local ephemeral `anvil.exe 1.10.1` Base historical forks (`75867854..=75867858`, `75868094..=75868100`). Used `evm_snapshot` / `evm_revert` before every candidate so earlier trades never consumed pool spreads for later candidates. Only `tx_status_success == Some(true)` diagnostic receipt `gasUsed` values are accepted.
  - **Fork Execution Results:**
    - `fork_exact_prod_succeeded`: **`0 / 21`** (`21 / 21` reverted under production `compute_min_onchain_profit_from_pct` with `MIN_NET_PROFIT_INR=1.0`, `USD_INR_RATE=85.0`).
    - `fork_diagnostic_1wei_succeeded`: **`21 / 21`** (`0` reverts, `0` incomplete evidence).
  - **Measured `FlashArbExecutor.executeArbitrageMulti` Gas (full 2-hop Balancer flash loan + swaps + repayment):**
    - **`min = 331,408` gas** (`idx=13`, `UniV3 -> UniV3`, `0.01 WETH`).
    - **`p50 = 396,040` gas** (`idx=10..12, 17..20`, `AeroV2 -> UniV3`).
    - **`max = 434,612` gas** (`idx=1, 3, 5, 7, 9`, `UniV3 -> AeroV2`, `25 USDC`).
    - *Key finding:* Measured median gas (`396,040`) is **+32% higher** than Phase 0.8.0.2.3's `300,000` estimate and **completely rules out** the hypothetical `150k–250k` cells that appeared positive in Phase 0.8.0.2.4.
  - **ABI Calldata vs Full Signed EIP-1559 Envelope L1 Data Fees (separate `GasPriceOracle.getL1Fee` calls):**
    - Envelope adds **`+391,708,269` to `+441,773,183` wei (+51% to +73%)** over ABI calldata alone:
      - `idx=0` (WETH, `75867854`): ABI `754,188,947` wei → signed tx **`1,182,850,826` wei** (`+428,661,879` wei).
      - `idx=1` (USDC, `75867854`): ABI `772,665,752` wei → signed tx **`1,168,069,382` wei** (`+395,403,630` wei).
      - `idx=14` (WETH, `75868096`): ABI `605,879,485` wei → signed tx **`1,047,652,668` wei** (`+441,773,183` wei).
  - **Priority-Fee Breakdown (`12` candidate blocks):**
    - `ORDINARY_NON_DEX_INCLUDED_TX`: `n=491`, `p25=0.001 gwei`, `p50=2,488,358 wei (~0.00249 gwei)`, `p75=15,625,001 wei`, `p90=41,836,283 wei`, `max=3,334,589,327 wei`.
    - `DEX_UNIVERSAL_ROUTER_OR_SWAP_TX`: `n=0` (`insufficient_sample=true`; BlastAPI public returned no receipts/matches for the listed router set in these `12` blocks).
    - `MULTISWAP_ARB_LIKE_TX`: `n=0` (`insufficient_sample=true`).
  - **Recalculated Profitability (measured fork gas + signed-tx L1 fee + historical baseFee + historical Balancer fee):**
    - `0 gwei` priority fee (base fee only): **`0 / 21` profitable** (`idx=14` best WETH: **`-468,683,126,505` wei**; `idx=15` best USDC: **`-1,336` = `-0.001336 USDC`**).
    - `ordinary_p50 (~0.00249 gwei)`: **`0 / 21` profitable**.
    - `0.001 gwei`: **`0 / 21` profitable**.
    - `0.01 gwei`: **`0 / 21` profitable**.
    - Loan-size sweeps (`32` points): **`0 / 32`** profitable at `0 gwei`, **`0 / 32`** at `0.001 gwei`.
  - **Overall Conclusion:** **`ROBUST_NEGATIVE_WITH_MEASURED_FORK_GAS_AND_SIGNED_TX_L1`**. The earlier `SENSITIVE` result in Phase 0.8.0.2.4 was strictly an artifact of untested `150k–200k` gas guesses. All `21` candidates and all `32` sweep points are robustly negative with actual measured `FlashArbExecutor.sol` fork gas and full signed EIP-1559 L1 data fees.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 123 — Phase 0.8.0.2.5: Expanded Base Mainnet Market Universe (`92` Validated Pools, `1,152` Directional Routes)
- **Phase 0.8.0.2.4.1 Qualifications Recorded (Phase Accepted & Closed):**
  1. The `21/21` successful fork simulations used diagnostic `1 wei` `_minOnChainProfit`; production `_minOnChainProfit` reverted all `21/21`.
  2. Competitive priority fees (`DEX_UNIVERSAL_ROUTER_OR_SWAP_TX` and `MULTISWAP_ARB_LIKE_TX`) remain unmeasured (`n = 0`).
  3. Phase 0.8.0.2.4.1 covered only `3` pools, `12` blocks, `21` candidates, and `32` loan-size sweep points.
- **Code Commit:** `5558266` (`bot/src/bin/expanded_market_universe.rs`, separate from this research-artifact commit)
- **CI Run:** `52108181447` (`Rust Test Suite`: passed in 1m42s, `Foundry Test Suite`: passed in 24s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --bin expanded_market_universe --locked --offline`: `2 / 2` passed (`185` total workspace tests expected across all crates).
  - `cargo build --release --locked --offline --bin expanded_market_universe`: passed with zero warnings.
- **Expanded Registry & Evaluation Report:** `reports/phase_0_8_0_2_5_expanded_market_universe.json` (snapshot block `75919691`, `https://base-mainnet.public.blastapi.io`; all prior reports preserved untouched).
  - **Tokens Verified On-Chain (`8` canonical Base tokens, `decimals()`, `symbol()`, `balanceOf(BALANCER_V2_VAULT)`):**
    - Borrowable from Balancer V2 Vault: `WETH` (`20.18 WETH`), `USDC` (`53,860 USDC`), `cbBTC` (`0.0156 cbBTC`), `DAI` (`1,205.6 DAI`), `USDbC` (`1,275.3 USDbC`).
    - Non-borrowable (excluded from borrow leg): `cbETH`, `wstETH`, `AERO`.
  - **Registry Discovery Stats (`discovery_wall_ms: 309,979`):**
    - `attempted_factory_lookups: 132`, `zero_address_no_pool: 36`, `rpc_lookup_failures: 0`, `excluded_pools: 4` (explicitly logged zero/unavailable liquidity or fee pools).
    - **`total_validated_pools: 92`** (`12` baseline `USDC/WETH` + **`80` newly validated** across `10` new pairs).
    - **By protocol:** `UniswapV3: 42`, `AerodromeV2: 20`, `AerodromeCL: 19`, `UniswapV2: 11`.
    - **By pair:** `USDC/WETH: 12`, `AERO/USDC: 11`, `USDC/cbBTC: 9`, `USDC/USDbC: 8`, `USDbC/WETH: 8`, `WETH/cbBTC: 8`, `WETH/cbETH: 8`, `WETH/wstETH: 8`, `AERO/WETH: 7`, `DAI/WETH: 7`, `DAI/USDC: 6`.
  - **Directional Routes (`total_validated_routes: 1,152`, `invalid_or_duplicate_routes_rejected: 0`):**
    - Note: `USDC/WETH` contains `264` bidirectional routes (`132` WETH-borrow + `132` USDC-borrow); baseline constant `132` reflects single-direction count in Phase 0.8.0.2.2.
    - **By pair:** `USDC/WETH: 264`, `USDC/cbBTC: 144`, `USDC/USDbC: 112`, `USDbC/WETH: 112`, `WETH/cbBTC: 112`, `AERO/USDC: 110`, `DAI/WETH: 84`, `DAI/USDC: 60`, `WETH/cbETH: 56`, `WETH/wstETH: 56`, `AERO/WETH: 42`.
  - **Unsupported Protocols Explicitly Excluded:** Uniswap V4, Curve/StableSwap, Balancer V2 swap pools (lender only), Maverick / PancakeSwap V3 / SushiSwap V3.
  - **Cross-Pair Stratified Snapshot Evaluation (`block 75919691`, `eval_wall_ms: 345,891`):**
    - `eval_routes_checked: 66` (round-robin across all `11` pairs), `eval_total_quote_attempts: 132`, `eval_quote_failures: 1` (`AerodromeV2 getAmountsOut failed`).
    - `positive_gross_candidates_count: 0`, `positive_net_candidates_0_gwei_count: 0` (using calibrated `396,040` gas median + signed-tx-sized L1 fee).
- **Limitations:** Single-block snapshot over a bounded stratified sample (`66` of `1,152` routes); not a multi-block historical replay. Does not establish profitability or non-profitability of Base arbitrage generally.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 124 — Phase 0.8.0.2.5.1: Corrective Cost-Model & Auditability Patch for Expanded Market Universe
- **Code Commit:** `81cef6c` (`bot/src/bin/expanded_market_universe.rs`, separate from this research-artifact commit)
- **CI Run:** `52110517255` (`Rust Test Suite`: passed in 1m6s, `Foundry Test Suite`: passed in 28s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `188` passed, `0` failed, `0` ignored (3 new tests: `test_missing_balancer_fee_or_l1_fee_fails_closed`, `test_signed_eip1559_envelope_matches_phase_0_8_0_2_4_1_structure`, `test_pair_tokens_match_rejects_mismatched_pool`).
  - `cargo build --release --locked --offline --bin expanded_market_universe`: passed with zero warnings.
- **Implemented Corrections (`bot/src/bin/expanded_market_universe.rs`):**
  1. **Fail-closed Balancer fee lookup:** removed `.unwrap_or(0)`; added `balancer_fee_lookup_status`, `balancer_fee_pct_e18`, `balancer_fee_error`, and pure helper `evaluate_weth_net_profit()` returning `(None, None, None)` when Balancer fee, L2 fee, or L1 fee is missing.
  2. **Exact signed EIP-1559 envelope for L1 fee estimation:** removed `vec![0xab; 560]` dummy payload and `CALIBRATED_SIGNED_TX_L1_FALLBACK_WEI`; reused `shared::calldata::encode_execute_arbitrage_multi` inside a real offline signed EIP-1559 transaction envelope (`TxEnvelope::Eip1559`) queried at exact snapshot block hash (`l1_fee_method: "EXACT_ENCODED_SIGNED_EIP1559_ENVELOPE"`).
  3. **Qualified gas assumptions:** explicitly labelled `396,040` as `PROVISIONAL_COMMON_ESTIMATE_FROM_PHASE_0_8_0_2_4_1_WETH_USDC_FORK_MEDIAN` and added `protocol_gas_references` reporting measured Phase `0.8.0.2.4.1` fork stats separately (`UniV3->UniV3`: `n=4, p50=338,338`; `AeroV2->UniV3`: `n=12, p50=396,040`; `UniV3->AeroV2`: `n=5, p50=434,612`; `UniV2 / AeroCL / non-WETH-USDC`: `n=0, UNMEASURED_PROVISIONAL_ESTIMATE`).
  4. **Auditable token & pair checks:** added `symbol_lookup_status`, `symbol_matches_expected`, `symbol_error`, `balancer_balance_status`, `balancer_balance_error`, and `Option<String>` balance (`None` on failure, never fabricated `0`), plus `pair_tokens_match(tk0, tk1, addr_a, addr_b)` validation on all discovered pools.
  5. **Accurate verification terminology:** renamed `independently_verified_rpc` → `exact_block_rpc_quote_completed` (same-provider exact-block RPC quote completion, not independent-provider or execution verification).
- **Corrective Report:** `reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json` (original `reports/phase_0_8_0_2_5_expanded_market_universe.json` preserved untouched).
  - Exact snapshot block `75919691`: `92` validated pools (`0` lookup failures, `4` excluded), `1,152` directional routes, `8/8` tokens `symbol_lookup_status=OK` / `symbol_matches_expected=true` / `balancer_balance_status=OK`, `balancer_fee_lookup_status=OK` (`0`), `l1_fee_method=EXACT_ENCODED_SIGNED_EIP1559_ENVELOPE`, `66` routes evaluated (`132` attempts, `1` quote failure), `0` positive-gross, `0` positive-net at `0 gwei`, `0` incomplete cost rows.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 125 — Phase 0.8.0.2.6: Multi-Window Route Evaluation & Second-RPC Cross-Verification
- **Phase 0.8.0.2.5.1 Qualifications Preserved:**
  1. Signed EIP-1559 envelope is **representative** (`REPRESENTATIVE_SIGNED_EIP1559_ENVELOPE` — throwaway key, dummy recipient, nonce=`1`), not the exact production signed transaction.
  2. L2 fee at `0 gwei` excludes priority fee and uses route-family references where measured (`UniV2 / AeroCL / non-WETH-USDC` remain provisional `396,040`).
  3. Tokens failing on-chain symbol lookup or mismatching expected symbol are now **strictly excluded** from route eligibility in `multiblock_route_eval.rs`.
  4. Balancer flash-loan fee (`0` at block `75919691`) is queried freshly at every evaluation block; never hardcoded globally.
- **Code Commit:** `2a54156` (`bot/src/bin/multiblock_route_eval.rs`, separate from this research-artifact commit)
- **CI Run:** `52112417199` (`Rust Test Suite`: passed in 1m21s, `Foundry Test Suite`: passed in 22s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --bin multiblock_route_eval --locked --offline`: `2 / 2` passed (`190` total workspace tests expected).
  - `cargo build --release --locked --offline --bin multiblock_route_eval`: passed with zero warnings.
- **Evaluation Report:** `reports/phase_0_8_0_2_6_multiblock_route_eval.json` (all prior reports preserved untouched).
  - **Providers:** Primary `https://base-mainnet.public.blastapi.io`; Independent secondary `https://base-rpc.publicnode.com`.
  - **Registry Loaded:** `8 / 8` strictly eligible tokens (`0` excluded), `92` pools, `1,152` eligible routes, `22` round-robin routes sampled per block across all `11` pairs.
  - **3 Separated Historical Windows (`75917691`, `75918691`, `75919691`):**
    - `early_window_minus_2000` (`75917691`): `baseFee=5,000,000`, `balancer_fee=OK (0)`, `22/22` quote pairs ok (`0` fail, `0` skips, `0` pos-gross).
    - `middle_window_minus_1000` (`75918691`): `baseFee=5,000,000`, `balancer_fee=OK (0)`, `22/22` quote pairs ok (`0` fail, `0` skips, `0` pos-gross).
    - `late_window_snapshot` (`75919691`): `baseFee=5,000,000`, `balancer_fee=OK (0)`, `22/22` quote pairs ok (`0` fail, `0` skips, `0` pos-gross).
  - **Totals:** `66 / 66` successful exact-block quote pairs (`0` failed, `0` zero-output skipped, `0` unavailable state skipped), `0` positive-gross, `0` cost-complete, `0` positive-net at `0 gwei`, `0` execution-simulated.
  - **Independent Second-Provider Checks (`https://base-rpc.publicnode.com`):** **`6 / 6` exact-wei matches on both legs** (`0` mismatches, `0` failures).
- **Limitations:** 3 separated single-block windows over a bounded stratified sample (`22` of `1,152` routes/block); not a full contiguous 30-day replay. Does not claim Base arbitrage is unprofitable generally.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 126 — Phase 0.8.0.2.6.1: Historical Protocol Fee Audit, Pool Existence Checks & Stratified Second-RPC Verification (`v2`)
- **Preservation Note:** Existing `multiblock_route_eval.rs`, `reports/phase_0_8_0_2_6_multiblock_route_eval.json`, and Step 125 remain completely untouched.
- **Code Commit:** `3ed90dd` (`bot/src/bin/multiblock_route_eval_v2.rs`, separate from this report commit)
- **CI Run:** `52114893109` (`Rust Test Suite`: passed in 1m25s, `Foundry Test Suite`: passed in 26s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --bin multiblock_route_eval_v2 --locked --offline`: `4 / 4` passed (`test_pool_existence_distinguishes_unborn_from_rpc_failure`, `test_historical_fee_record_tracks_changes_and_unavailable`, `test_stratified_selection_covers_diverse_pairs_combos_and_borrows`, `test_cost_funnel_fails_closed_for_missing_inputs_and_non_weth`).
  - `cargo build --release --locked --offline --bin multiblock_route_eval_v2`: passed with zero warnings.
- **Audit of `quote_leg_at_block()` Fee Mutability:**
  - `UniswapV2`: static `30` bps embedded in pair contract.
  - `UniswapV3`: immutable fee tier tied to pool deployment identity.
  - `AerodromeV2`: mutable factory fee (`getFee(pool, stable)`) — resolved explicitly at exact `blockHash` and fails closed on error.
  - `AerodromeCL`: mutable pool dynamic fee (`pool.fee()`) — resolved explicitly at exact `blockHash` and fails closed on error (quoter uses immutable `tickSpacing`).
- **Report:** `reports/phase_0_8_0_2_6_1_multiblock_route_eval_v2.json` (`https://base-mainnet.public.blastapi.io` primary, `https://base-rpc.publicnode.com` secondary).
  - **Historical Pool Existence (`eth_getCode` at exact `blockHash`):** **`78 / 78` existed** (`0` not-yet-deployed, `0` RPC lookup failures).
  - **Quote Funnels (`3` windows × `22` routes):** `66 / 66` successful exact-block quote pairs (`0` failed, `0` zero-output skipped, `0` unavailable state skipped), `0` positive-gross, `0` cost-complete, `0` positive-net at `0 gwei`, `0` execution-simulated.
  - **Cost Funnel Note:** Cost funnel was **not exercised live** because `0` positive-gross candidates occurred in this sample; unit tests verify fail-closed handling for missing Balancer fee, missing L1 fee, missing base fee, and non-WETH borrow assets.
  - **Truly Stratified Second-Provider Verification (`18 / 18` exact-wei matches on both legs, `0` mismatches, `0` failures):**
    - By window: `early_window_minus_2000: 6`, `middle_window_minus_1000: 6`, `late_window_snapshot: 6`.
    - By pair (`6` distinct pairs): `AERO/USDC: 3`, `AERO/WETH: 3`, `DAI/USDC: 3`, `DAI/WETH: 3`, `USDC/USDbC: 3`, `USDC/WETH: 3`.
    - By borrow symbol: `WETH: 9`, `USDC: 6`, `DAI: 3`.
    - By protocol combo: `UniswapV2->UniswapV3: 18` (explicitly disclosed: because registry ordering lists `UniswapV2` pools first in each pair, this 22-route sample only selected `UniswapV2->UniswapV3` routes; therefore `historical_fee_lookups_total = 0` live, while mutable `AerodromeCL`/`AerodromeV2` historical fee resolution is implemented and unit-tested).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 127 — Phase 0.8.0.2.6.2: Protocol-Stratified Historical Quote Validation (`v3`)
- **Preservation Note:** Existing `multiblock_route_eval.rs`, `multiblock_route_eval_v2.rs`, their reports (`phase_0_8_0_2_6_multiblock_route_eval.json`, `phase_0_8_0_2_6_1_multiblock_route_eval_v2.json`), and Steps 125–126 remain completely untouched.
- **Code Commit:** `c0da239` (`bot/src/bin/multiblock_route_eval_v3.rs`, separate from this report commit)
- **CI Run:** `52116241845` (`Rust Test Suite`: passed in 1m19s, `Foundry Test Suite`: passed in 22s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `197` passed, `0` failed (including `3 / 3` new tests in `multiblock_route_eval_v3`: `test_protocol_first_selector_guarantees_every_combo`, `test_code_existence_strict_states`, `test_checked_cost_funnel_positive_gross_tax_and_overflow`).
  - `cargo build --release --locked --offline --bin multiblock_route_eval_v3`: passed.
- **Report:** `reports/phase_0_8_0_2_6_2_protocol_stratified_eval_v3.json` (`https://base-mainnet.public.blastapi.io` primary, `https://base-rpc.publicnode.com` secondary; `--routes-per-block 16`).
  - **Protocol-First Stratification:** **`15 / 15` distinct available directional protocol combinations sampled** (`0` unavailable target combos; `1,152` eligible routes from `8 / 8` verified tokens and `92` registry pools).
  - **Batched `eth_getCode` Historical Pool Existence (All `92` Registry Pools × `3` Windows):** **`276 / 276` `EXISTED`** (`0` `NOT_YET_DEPLOYED`, `0` `INVALID_BYTECODE`, `0` `RPC_LOOKUP_FAILED`).
  - **Historical Aerodrome Fee Validation (`blockHash`):** **`45 / 45` `OK`** (`AerodromeCL: 21`, `AerodromeV2: 24`; `0` unavailable, `0` changed from snapshot). Explicitly distinguishes:
    - `audit_fee_value` queried separately at exact `blockHash` (`AERODROME_CL_POOL_FEE_AT_BLOCK_HASH` / `AERODROME_V2_FACTORY_GETFEE_AT_BLOCK_HASH`),
    - `quote_fee_consumption = INTERNAL_ONCHAIN_ROUTER_OR_QUOTER_AT_BLOCK_HASH`,
    - `fee_proven_matching_quote = false` (until local-quoter parity cross-check is attached).
  - **Quote Funnels (`3` windows: `75917691`, `75918691`, `75919691`):**
    - `early_window_minus_2000` (`75917691`): `baseFee=5,000,000`, `balancer_fee=OK (0)`, `16 / 16` ok (`0` fail, `0` skips, `0` pos-gross).
    - `middle_window_minus_1000` (`75918691`): `baseFee=5,000,000`, `balancer_fee=OK (0)`, `16 / 16` ok (`0` fail, `0` skips, `0` pos-gross).
    - `late_window_snapshot` (`75919691`): `baseFee=5,000,000`, `balancer_fee=OK (0)`, `16 / 16` ok (`0` fail, `0` skips, `0` pos-gross).
    - **Totals:** `48 / 48` successful exact-block quote pairs (`0` failed, `0` zero-output skipped, `0` unavailable state skipped), `0` positive-gross, `0` cost-complete, `0` positive-net at `0 gwei`, `0` execution-simulated.
  - **Cost Funnel Note:** Checked-arithmetic cost funnel was **not exercised live** (`0` positive-gross candidates in this sample); synthetic positive-gross, tax, missing-input, non-WETH, and overflow handling are verified in unit tests.
  - **Independent Second-Provider Verification (`https://base-rpc.publicnode.com`):** **`48 / 48` exact-wei matches on both legs** (`0` mismatches, `0` failures).
    - By window: `early_window_minus_2000: 16`, `middle_window_minus_1000: 16`, `late_window_snapshot: 16`.
    - By pair (`11 / 11` pairs): `USDC/WETH: 18`; `AERO/USDC`, `AERO/WETH`, `DAI/USDC`, `DAI/WETH`, `USDC/USDbC`, `USDC/cbBTC`, `USDbC/WETH`, `WETH/cbBTC`, `WETH/cbETH`, `WETH/wstETH` (`3` each).
    - By protocol combo (`15 / 15` combos): `AerodromeCL->AerodromeV2: 6`; all other `14` combos (`3` each).
    - By borrow symbol (`5 / 5` borrowable symbols): `WETH: 27`, `USDC: 9`, `DAI: 6`, `USDbC: 3`, `cbBTC: 3`.
- **Limitations:** 3 separated single-block windows over a protocol-stratified sample (`16` of `1,152` routes/block); not a full 30-day contiguous replay; does not claim Base arbitrage is unprofitable generally.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 128 — Phase 0.8.0.2.6.3: Historical Pool Identity & Aerodrome Fee-to-Quote Parity (`v4`)
- **Preservation Note:** Existing `multiblock_route_eval.rs`, `multiblock_route_eval_v2.rs`, `multiblock_route_eval_v3.rs`, their reports, and Steps 125–127 remain completely untouched.
- **Code Commit:** `da150ad` (`bot/src/bin/multiblock_route_eval_v4.rs`, separate from this report commit)
- **CI Run:** `52118900332` (`Rust Test Suite`: passed in 1m21s, `Foundry Test Suite`: passed in 25s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `201` passed, `0` failed (including `4 / 4` new tests in `multiblock_route_eval_v4`: `test_pool_identity_classifier_rejects_code_only_and_each_mismatch`, `test_eip1167_minimal_proxy_detection_and_bytecode_decode`, `test_aerodrome_dynamic_fee_change_regression_cl_and_v2`, `test_checked_envelope_and_loan_scale_reject_overflow`).
  - `cargo build --release --locked --offline --bin multiblock_route_eval_v4`: passed.
  - Local `forge` invoked from workspace root failed due to import paths/Unicode workspace path; Foundry contracts (unchanged) passed in GitHub Actions CI run `52118900332`.
- **Report:** `reports/phase_0_8_0_2_6_3_pool_identity_and_fee_parity.json` (`https://base-mainnet.public.blastapi.io` primary, `https://base-rpc.publicnode.com` secondary; `--parity-pools-per-proto 3`).
  - **1. Historical Pool Identity (`92` pools × `3` windows = `276` checks at exact `blockHash`):**
    - **`153 / 276` `VERIFIED`**, `0` `NOT_YET_DEPLOYED`, `0` `INVALID_BYTECODE`, **`123` `UNEXPECTED_BYTECODE`**, **`0` `FACTORY_MISMATCH`**, **`0` `TOKEN_MISMATCH`**, **`0` `CONFIG_MISMATCH`**, **`0` `RPC_LOOKUP_FAILED`**.
    - **Proxy Detection:** `117` EIP-1167 minimal proxy checks (`0` EIP-1967):
      - `AerodromeCL` (`57/57 VERIFIED`): `1` runtime hash (`0xacd6710f7037ad095b1e4d5f8ee5b2681069cb4dd316e77e4e0cb8f85716a2a1`), `1` EIP-1167 implementation (`0xec8e5342b19977b4ef8892e02d8daecfa1315831`).
      - `AerodromeV2` (`60/60 VERIFIED`): `1` runtime hash (`0x7dd6ffe6daf4e82054c91becd71b8c9ba0a135f0f403da1ef7b0f81bb8ba4408`), `1` EIP-1167 implementation (`0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7`).
      - `UniswapV2` (`33/33 VERIFIED`): `1` runtime hash (`0x5b83bdbcc56b2e630f2807bbadd2b0c21619108066b92a58de081261089e9ce5`).
    - **Exact Explanation for `123` `UNEXPECTED_BYTECODE` Flags:** All `123` are `UniswapV3` checks from factory `0x33128a8fc17869897dce68ed026d694621f6fdfd`. Every one of the `126/126` `UniswapV3` checks passed `factory()`, reverse `factory.getPool()`, `token0()`, `token1()`, and `fee()` tier checks (`0` mismatches). Because `UniswapV3` embeds immutable constructor arguments directly in deployed runtime bytecode, all `42` distinct pools have `42` distinct `keccak256` hashes; `3` matched the single arbitrary dominant hash and `41 × 3 = 123` were flagged `UNEXPECTED_BYTECODE` by the unmasked cohort-hash check. A future check should mask immutable slots or verify against factory deployment-code hash instead of raw runtime hash.
  - **2. Historical Aerodrome Fee Retrieval (`blockHash`):** **`18 / 18` `OK`** (`AerodromeCL: 9`, `AerodromeV2: 9`; `0` unavailable, **`2` live dynamic-fee changes vs registry snapshot**).
  - **3. Independent Aerodrome Fee-to-Quote Parity (`quote_pool_local` vs `quote_leg_at_block`):** **`18 / 18` `PARITY_EXACT_MATCH`** (`0` mismatches, `0` unavailable; `AerodromeCL: 9/9`, `AerodromeV2: 9/9`):
    - **Live Dynamic-Fee-Change Parity (`0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59`, `AerodromeCL`, `USDC/WETH`, snapshot fee `169` pips):**
      - `75917691`: historical fee **`247` pips** (`changed=true`) → local `15938698` == RPC `15938698` (`abs_diff_wei=0`).
      - `75918691`: historical fee **`278` pips** (`changed=true`) → local `15912372` == RPC `15912372` (`abs_diff_wei=0`).
      - `75919691`: historical fee `169` pips (`changed=false`) → local `15917224` == RPC `15917224` (`abs_diff_wei=0`).
    - Also verified a **2-tick crossing** (`0xaad23a67f2ac693abbe543489aeb3f24f561d517`, `AerodromeCL`, `ticks_crossed=2`, `397819 == 397819`, `abs_diff_wei=0`) and **AerodromeV2 stable** (`0x3548029694fbb241d45fb24ba0cd9c9d4e745f16`, `5` bps, `15845699 == 15845699`, `abs_diff_wei=0`).
  - **4. Provider Agreement (Separate Measurement):** Preserved `v3` report (`reports/phase_0_8_0_2_6_2_protocol_stratified_eval_v3.json`) stands as historical evidence (`48/48` exact-wei matches across `15/15` protocol combos, `11/11` pairs, `5/5` borrow symbols). `v4_secondary_checks_count = 0`.
  - **5. Execution Evidence (Separate Measurement):** `0` positive-gross, `0` cost-complete, `0` positive-net at `0 gwei`, `0` execution-simulated.
  - **6. Checked Arithmetic Cleanup:** Replaced `saturating_add` in `build_representative_signed_envelope_checked` and `saturating_pow` in `default_loan_for_symbol_checked` with explicit checked arithmetic and overflow errors.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending reviewer approval.

---

### Step 129 — Phase 0.8.0.2.6.4: UniswapV3 Runtime Identity Verification Correction (`v5`)
- **Preservation Note:** Existing `multiblock_route_eval.rs`, `v2`, `v3`, `v4`, all prior reports, and Steps 125–128 remain completely untouched.
- **Code Commit:** `183bd6d` (`bot/src/bin/multiblock_route_eval_v5.rs` and `bot/fixtures/univ3_base_masked_template.bin`, separate from this report commit)
- **CI Run:** `52121785513` (`Rust Test Suite`: passed in 1m17s, `Foundry Test Suite`: passed in 22s)
- **Local Verification:**
  - `cargo fmt --all -- --check`: passed.
  - `cargo test --workspace --locked --offline`: `204` passed, `0` failed (including `3 / 3` new tests in `multiblock_route_eval_v5` using the real 22,142-byte Base Mainnet masked template fixture: `test_real_univ3_template_two_different_immutables_pass`, `test_modified_executable_byte_and_wrong_immutable_fail`, `test_all_v5_failure_classifications_and_malformed_bytecode`).
  - `cargo build --release --locked --offline --bin multiblock_route_eval_v5`: passed.
- **Canonical UniswapV3 Masked Template Specification:**
  - Length: **`22,142` bytes** (`bot/fixtures/univ3_base_masked_template.bin`).
  - Masked `keccak256` hash: **`0x625b6d8f5997d0c283ff977419660c618cb36c48553129d0ecbb8c7bcde0c9ca`**.
  - All **`27` `PUSH32` (`0x7f`) immutable word slots** validated against exact expected pool values before masking:
    - `factory` (`3`): `8315`, `8829`, `10457`
    - `token0` (`6`): `2258`, `4853`, `6740`, `7822`, `9150`, `15650`
    - `token1` (`6`): `4551`, `6789`, `7924`, `9284`, `10529`, `15979`
    - `self` / `original` (`1`): `11259`
    - `fee` (`4`): `3311`, `6603`, `6658`, `10565`
    - `tickSpacing` (`4`): `3072`, `10493`, `19402`, `19452`
    - `maxLiquidityPerTick` (`3`): `8174`, `19295`, `19350`
- **Report:** `reports/phase_0_8_0_2_6_4_univ3_runtime_identity.json` (`https://base-mainnet.public.blastapi.io`, same 3 historical block hashes as `v4`: `75917691`, `75918691`, `75919691`).
  - **Overall Outcomes (`276` checks):** **`276 / 276` `VERIFIED`** (`0` `NOT_YET_DEPLOYED`, `0` `INVALID_BYTECODE`, `0` `UNEXPECTED_BYTECODE`, `0` `FACTORY_MISMATCH`, `0` `TOKEN_MISMATCH`, `0` `CONFIG_MISMATCH`, `0` `IMPLEMENTATION_MISMATCH`, `0` `RPC_LOOKUP_FAILED`, `0` `IDENTITY_INCOMPLETE`).
  - **By Protocol:**
    - `UniswapV3`: **`126 / 126` `VERIFIED`** (`42` distinct raw runtime hashes, all `126` matched masked template `0x625b6d8f...c9ca` + all 27 immutable extractions + `factory()`, reverse `getPool()`, `token0()`, `token1()`, `fee()`).
    - `AerodromeV2`: **`60 / 60` `VERIFIED`** (`1` EIP-1167 proxy hash; implementation `0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7`, `21,057` bytes, `keccak256 = 0xd22754a0a3b39db7298dbbc2be1e34b34320988ea67065c85fa28ae66c02d31e`, `VERIFIED_NONEMPTY_RUNTIME` across all 3 windows).
    - `AerodromeCL`: **`57 / 57` `VERIFIED`** (`1` EIP-1167 proxy hash; implementation `0xec8e5342b19977b4ef8892e02d8daecfa1315831`, `24,279` bytes, `keccak256 = 0x772fb5c610b40a122036f544e5b9b5bce6becb19db9524331289d1aaed2d5888`, `VERIFIED_NONEMPTY_RUNTIME` across all 3 windows).
    - `UniswapV2`: **`33 / 33` `VERIFIED`** (`1` exact runtime hash).
- **Preserved Historical Evidence & Limitations:**
  - `v4` (`reports/phase_0_8_0_2_6_3_pool_identity_and_fee_parity.json`): Aerodrome fee-to-quote parity `18/18` exact-wei (incl. 2 live dynamic-fee changes on `0xb2cc224c...`: `169->247` and `169->278` pips). Not re-run in `v5`.
  - `v3` (`reports/phase_0_8_0_2_6_2_protocol_stratified_eval_v3.json`): `48/48` second-provider quote agreement.
  - EIP-1167 proxy implementation checks verify nonempty historical runtime bytecode and record `keccak256` hash; they do not compare against an external audited source-build artifact.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 130 — Phase 0.8.0.2.6.5: Proxy Implementation Authenticity & Validation Consolidation
- **Preservation Note:** Existing `v1`–`v5` source files, fixtures, reports, and Steps 125–129 remain completely untouched. No code changes were made in this consolidation phase.
- **Report:** `reports/phase_0_8_0_2_6_5_validation_consolidation.json`
- **Aerodrome Factory-to-Proxy-Implementation Consistency (On-Chain at Exact `blockHash` across `75917691`, `75918691`, `75919691`):**
  - `AerodromeV2` `PoolFactory` (`0x420dd381b31aef6683db6b902084cb0ffece40da`) `implementation()` (`0x5c60da1b`): returned `0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7` across all 3 windows — exact match to all `20` EIP-1167 proxy pools (`21,057` bytes, `keccak256 = 0xd22754a0a3b39db7298dbbc2be1e34b34320988ea67065c85fa28ae66c02d31e`, unchanged across all 3 windows).
  - `AerodromeCL` `CLFactory` (`0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a`) `poolImplementation()` (`0xcefa7799`): returned `0xec8e5342b19977b4ef8892e02d8daecfa1315831` across all 3 windows — exact match to all `19` EIP-1167 proxy pools (`24,279` bytes, `keccak256 = 0x772fb5c610b40a122036f544e5b9b5bce6becb19db9524331289d1aaed2d5888`, unchanged across all 3 windows).
  - **Source-Build Authenticity Classification:** **`IDENTITY_INCOMPLETE`** — no locally reproduced Aerodrome source-build bytecode artifact (matching exact compiler version, optimizer runs, and metadata hash) was available in this environment to independently reproduce either implementation hash. Nonempty bytecode and factory-declared equality are explicitly kept separate from external source-build authentication.
- **Consolidated Validation Layers (Programmatically Read from Untouched `v3`/`v4`/`v5` Reports):**
  1. **Pool Identity (`v5`, `183bd6d` / `3e47d90`, CI `52121785513`):** `276 / 276` checks passed evaluator criteria (`UniswapV3: 126/126` via canonical `22,142`-byte masked template `0x625b6d8f5997d0c283ff977419660c618cb36c48553129d0ecbb8c7bcde0c9ca` + `27` `PUSH32` immutables; `AerodromeV2: 60/60`; `AerodromeCL: 57/57`; `UniswapV2: 33/33`), qualified by `IDENTITY_INCOMPLETE` for Aerodrome source-build authentication.
  2. **Aerodrome Fee-to-Quote Parity (`v4`, `da150ad` / `faa00a0`, CI `52118900332`):** `18 / 18` exact-wei matches (`AerodromeCL: 9/9`, `AerodromeV2: 9/9`), including `2` live dynamic-fee changes on `0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59` (`169->247` pips at `75917691`, `169->278` pips at `75918691`, both `abs_diff_wei=0`).
  3. **Second-Provider Quote Agreement (`v3`, `c0da239` / `866072c`, CI `52116241845`):** `48 / 48` exact-wei matches on both legs across `15/15` protocol combos, `11/11` pairs, and `5/5` borrowable symbols (`blastapi.io` vs `publicnode.com`).
  4. **Execution Economics:** `NOT_ESTABLISHED` (`0` positive-gross, `0` cost-complete, `0` positive-net at `0 gwei`, `0` execution-simulated).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 131 — Phase 0.8.0.2.6.6: Reproducible Implementation Build Verification & Raw RPC Evidence
- **Preservation Note:** Existing `v1`–`v5` code, fixtures, reports, and Steps 125–130 remain completely untouched. No Rust or Solidity source code was modified.
- **Artifacts:**
  - `reports/phase_0_8_0_2_6_6_reproducible_impl_verification.json`
  - `reports/phase_0_8_0_2_6_6_raw_rpc_evidence.json` (`12` replayable raw JSON-RPC requests/responses: both Aerodrome factories + both implementation `eth_getCode` calls across all 3 historical block hashes `75917691`, `75918691`, `75919691`).
- **Embedded On-Chain CBOR Metadata Trailers Extracted Directly from Historical Runtime Bytecode:**
  - `AerodromeV2` (`0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7`, `21,057` bytes, `0xd22754a0...d31e`): `cbor_meta_len=51`, embedded `solc 0.8.19`, `cbor_hex=a2646970667358221220c07dfc7f33168ee9ed70224f07e30193416994e9ede62c1f4c6f34515fb5181b64736f6c6343000813`.
  - `AerodromeCL` (`0xec8e5342b19977b4ef8892e02d8daecfa1315831`, `24,279` bytes, `0x772fb5c6...888`): `cbor_meta_len=51`, embedded `solc 0.7.6`, `cbor_hex=a2646970667358221220906b305a6de66ea648a9477a316ac116f4677e4d1e2d20911772df97e207370064736f6c6343000706`.
- **Sourcify v2 Verified Metadata & Exact Byte-Level Discrepancy Audit:**
  - **`AerodromeV2` (`Pool.sol:Pool`, Sourcify `matchId: 59572`, verified `2024-08-08T10:40:23Z`):**
    - `creationMatch: "match"`, `runtimeMatch: "match"`.
    - `solc 0.8.19+commit.7dd6d404`, `optimizer: {enabled: true, runs: 200}`, `evmVersion: "paris"`, `metadata: {bytecodeHash: "ipfs"}`, `1` source file.
    - `sourcify.onchainBytecode == historical eth_getCode`: **`True`** (`21,057` bytes).
    - `recompiledBytecode vs onchainBytecode`: **`183` differing raw bytes** across `9` declared transformations (`7` `immutable` slots at `5663, 5708, 12713, 12756, 12799, 12881, 12921`; `2` `cborAuxdata` slots at `20951, 21004`).
  - **`AerodromeCL` (`contracts/core/CLPool.sol:CLPool`, Sourcify `matchId: 4300095`, verified `2024-08-09T01:52:14Z`):**
    - `creationMatch: "match"`, `runtimeMatch: "match"`.
    - `solc 0.7.6+commit.7338295f`, `optimizer: {enabled: true, runs: 200}`, `evmVersion: "istanbul"`, `metadata: {bytecodeHash: "ipfs"}`, `33` source files, linked libraries `NFTSVG` (`0xe1c8e08dd0641c568c2abe78a745ea60aaf92c04`) & `NFTDescriptor` (`0x0681d141da398e567a677f0eaf13c8815c4ec818`).
    - `sourcify.onchainBytecode == historical eth_getCode`: **`True`** (`24,279` bytes).
    - `recompiledBytecode vs onchainBytecode`: **`30` differing raw bytes** inside `1` declared `cborAuxdata` trailer (`offset: 24226`); all `24,226` executable bytes match.
- **Strict Reproducibility Verdict:** **`IDENTITY_INCOMPLETE`** — criteria were NOT loosened. Neither raw unmasked runtime bytecode equals Sourcify's unmasked `recompiledBytecode`, and neither historical compiler (`0.8.19` / `0.7.6`) was executed locally in this environment.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 132 — Phase 0.8.0.2.6.7: Complete Replayable Raw RPC Evidence & Three-Way Status Separation
- **Preservation Note:** Existing `v1`–`v5` code, fixtures, all prior reports (incl. `0.8.0.2.6.6`), and Steps 125–131 remain completely untouched. No Rust or Solidity source code was modified.
- **Artifacts:**
  - `reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json` (`284` KB; **all `12` complete, untruncated raw JSON-RPC requests & responses**, including the full `result` hex string for all `6` `eth_getCode` calls plus prefix/suffix/length, SHA-256, and recomputed Keccak-256).
  - `reports/phase_0_8_0_2_6_7_reproducible_build_audit.json` (immutable Sourcify v2 metadata URLs, SHA-256 digests of full Sourcify responses and `stdJsonInput`, and explicit three-way status separation).
- **Recomputed Keccak-256 Verification (`6 / 6` Exact Matches Across `75917691`, `75918691`, `75919691`):**
  - `AerodromeV2` (`0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7`, `21,057` bytes, `3/3` windows): `0xd22754a0a3b39db7298dbbc2be1e34b34320988ea67065c85fa28ae66c02d31e` (`match = True`).
  - `AerodromeCL` (`0xec8e5342b19977b4ef8892e02d8daecfa1315831`, `24,279` bytes, `3/3` windows): `0x772fb5c610b40a122036f544e5b9b5bce6becb19db9524331289d1aaed2d5888` (`match = True`).
- **Explicit Three-Way Status Separation:**
  - **`SOURCIFY_VERIFIED`:** Both `AerodromeV2` (`matchId: 59572`) and `AerodromeCL` (`matchId: 4300095`) (`creationMatch=match`, `runtimeMatch=match`; SHA-256 of full Sourcify API response & `stdJsonInput` recorded).
  - **`LOCAL_REPRODUCTION_VERIFIED`:** **Not achieved** — `SOURCIFY_VERIFIED` is never automatically promoted to `LOCAL_REPRODUCTION_VERIFIED`.
  - **`IDENTITY_INCOMPLETE`:** Retained honestly for local exact-compiler reproduction because only `solc 0.8.20` is cached locally in `~/.svm` (neither pinned `0.8.19+commit.7dd6d404` nor `0.7.6+commit.7338295f` is installed locally).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 133 — Phase 0.8.0.2.6.8: Self-Contained Sourcify Archive & Local Pinned `solc` Reproduction
- **Preservation Note:** Existing `v1`–`v5` code, fixtures, all prior reports (`0.8.0.2.6`–`0.8.0.2.6.7`), and Steps 125–132 remain completely untouched. No Rust or Solidity source code was modified.
- **Self-Contained Archive (`reports/archive/`):**
  - `sourcify_v2_aerodrome_v2_8453_0xa4e46b4f.json` (`765,543` B, SHA-256 `0x7bcd9dd8e42d9592ff11b4a57086e61a260f7146f1962458b31e92675bdd4acd`, matches `0.8.0.2.6.7`).
  - `std_json_aerodrome_v2_0_8_19.json` (`133,854` B, SHA-256 `0x812f4cd7dbd059da4f56769511eed3f09704ef2b1d49d573a95962847c5f4dda`, matches `0.8.0.2.6.7`).
  - `sourcify_v2_aerodrome_cl_8453_0xec8e5342.json` (`964,770` B, SHA-256 `0x25506d134e1c8808865396a136c87b052c3ff88eafbb0e11724d5992ebd918b4`, matches `0.8.0.2.6.7`).
  - `std_json_aerodrome_cl_0_7_6.json` (`176,331` B, SHA-256 `0x8f2dfcc1235129192050206b1cf31097ff68ac59f6cd52e318b3e9d7dada1451`, matches `0.8.0.2.6.7`).
- **Official Pinned Compiler Binaries Installed Outside Repo (`%USERPROFILE%\.svm\`):**
  - `solc 0.8.19+commit.7dd6d404.Windows.msvc`: SHA-256 `0x00d3b5ca64b097964ed6d70d9805a63fdd27113b07c1b2559dbfdd579f994508` (matches `binaries.soliditylang.org/windows-amd64/list.json`).
  - `solc 0.7.6+commit.7338295f.Windows.msvc`: SHA-256 `0x9214e06741c5cb51a61d745697c905f37480c0c8da1d5ac69e3bacda0063dfa5` (matches `binaries.soliditylang.org/windows-amd64/list.json`).
- **Local Reproduction Results (`reports/phase_0_8_0_2_6_8_local_reproduction_report.json`):**
  - **`AerodromeV2` (`Pool.sol:Pool`, `solc 0.8.19+commit.7dd6d404`):**
    - `21,057 == 21,057` bytes; `hist_k256 = 0xd22754a0a3b39db7298dbbc2be1e34b34320988ea67065c85fa28ae66c02d31e`; `local_k256 = 0x65ce6f3ff1298a37cb35407b75580ab7a55dfff6cbecb4e00788bf9c070e3094`.
    - `total_diff_bytes_inside_declared = 183` (`7` compiler `immutableReferences` groups + `2` `cborAuxdata` ranges `[21004, 21055]`, `[20951, 21002]`).
    - **`unexplained_diff_bytes_outside_declared = 0` → `SOURCIFY_VERIFIED` + `LOCAL_REPRODUCTION_VERIFIED`.**
  - **`AerodromeCL` (`contracts/core/CLPool.sol:CLPool`, `solc 0.7.6+commit.7338295f`):**
    - `24,279 == 24,279` bytes; `hist_k256 = 0x772fb5c610b40a122036f544e5b9b5bce6becb19db9524331289d1aaed2d5888`; `local_k256 = 0x43f2b027847caaf55c029878dad3a51f3a2dc72201b982eb4053cf1622ea90d3`.
    - `total_diff_bytes_inside_declared = 30` (`1` `cborAuxdata` range `[24226, 24277]`; all `24,226` executable bytes 100% identical).
    - **`unexplained_diff_bytes_outside_declared = 0` → `SOURCIFY_VERIFIED` + `LOCAL_REPRODUCTION_VERIFIED`.**
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 134 — Phase 0.8.0.2.6.9: Standalone Offline Byte-by-Byte Reproduction Verifier & Audit Report
- **Preservation Note:** Existing `v1`–`v5` Rust/Solidity code, fixtures, all prior reports (`0.8.0.2.6`–`0.8.0.2.6.8`), archive files, and Steps 125–133 remain completely untouched. No trading engine or execution code was modified.
- **Standalone Offline Verifier Script:** `scripts/verify_aerodrome_reproduction.py` (`network_calls_made = 0`; consumes only `reports/archive/*` and `reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json`; exits non-zero on any unexplained byte outside validated exclusions).
- **Machine-Readable Audit Report:** `reports/phase_0_8_0_2_6_9_standalone_reproduction_audit.json` (contains exact compiler invocation, binary SHA-256 & version string, all 4 archive SHA-256 verifications, local/historical SHA-256 & Keccak-256, separate `compiler_immutableReferences` and `sourcify_cborAuxdata` exclusion tables with CBOR `0xa26469706673` magic-header validation, and the **complete list of all `183` + `30` = `213` differing byte offsets**).
- **Verified Results (Exit Code `0`):**
  - **`AerodromeV2` (`Pool.sol:Pool`, `solc 0.8.19+commit.7dd6d404`):** `21,057` bytes, `total_diffs = 183` (`compiler_immutableReferences = 119`, `sourcify_cborAuxdata = 64`, **`unexplained = 0`**) → **`LOCAL_REPRODUCTION_VERIFIED`**.
  - **`AerodromeCL` (`contracts/core/CLPool.sol:CLPool`, `solc 0.7.6+commit.7338295f`):** `24,279` bytes, `total_diffs = 30` (`compiler_immutableReferences = 0`, `sourcify_cborAuxdata = 30`, **`unexplained = 0`**) → **`LOCAL_REPRODUCTION_VERIFIED`**.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 135 — Phase 0.8.0.2.6.10: Hardened Fail-Closed Offline Reproduction Verifier (`v2`)
- **Preservation Note:** Existing `scripts/verify_aerodrome_reproduction.py` (`v1`), `reports/phase_0_8_0_2_6_9_standalone_reproduction_audit.json`, all prior reports (`0.8.0.2.6`–`0.8.0.2.6.8`), archive files, Rust/Solidity source code, and Steps 125–134 remain completely untouched.
- **New Artifacts:**
  - `scripts/verify_aerodrome_reproduction_v2.py` — **zero `assert` statements** (all validations use `require()` raising `VerificationError` / returning non-zero even under `python -O` / `PYTHONOPTIMIZE=1`); explicitly reads & SHA-256-hashes **all `6` input files** (incl. `phase_0_8_0_2_6_7_reproducible_build_audit.json`); validates **all `6` historical `eth_getCode` responses** (address, blockHash, request/response ID, hex validity, Keccak-256, and byte-for-byte equality across all `3` windows); validates full 51-byte Solidity CBOR metadata layout (`a264697066735822` + `1220` CIDv0 + `64736f6c6343` + semver + `0x0033` length suffix) in both local and historical bytecode.
  - `scripts/test_verify_aerodrome_reproduction_v2.py` — `5` regression tests covering normal Python & `python -O`, corrupted archive SHA-256, missing RPC response, altered bytecode, and wrong compiler SHA-256.
  - `reports/phase_0_8_0_2_6_10_hardened_reproduction_audit.json` (SHA-256 `0x67b108e1dafbfa48058c98f6bd98730cd55f51c8b3a4ac4a07b3a7ccb75ca9ff`).
- **Verification Results:**
  - Python version: `3.15.2`
  - `python -O scripts/verify_aerodrome_reproduction_v2.py`: **`exit 0`** (`python_optimize_flag = 1`, `network_calls_made = 0`, `all_6_historical_getcode_checks = 6/6`, `AerodromeV2: 183 = 119 imm + 64 cbor + 0 unexplained`, `AerodromeCL: 30 = 0 imm + 30 cbor + 0 unexplained`, `overall_status = LOCAL_REPRODUCTION_VERIFIED`).
  - `python scripts/test_verify_aerodrome_reproduction_v2.py -v`: **`exit 0`** (`5 / 5` passed in `10.423s`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 136 — Phase 0.8.0.2.6.11: Evidence Integrity Anchoring & Sourcify/RPC Cross-Validation (`v3`)
- **Preservation Note:** Existing `v1`/`v2` verifier scripts, all prior reports (`0.8.0.2.6`–`0.8.0.2.6.10`), archive files, Rust/Solidity source code, and Steps 125–135 remain completely untouched.
- **New Artifacts:**
  - `scripts/verify_aerodrome_reproduction_v3.py` — zero `assert` statements; adds:
    1. **Independently pinned SHA-256 anchors** for `phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json` (`0xdb8e46a02b6580f2c27e80fded0465937e30ac6ba09cdcd97f201bcc2e3dc5ae`) and `phase_0_8_0_2_6_7_reproducible_build_audit.json` (`0xebc7e1d95ad4b50960e839443a6672a0601b087bbc357fe3d35b2be4172cb878`) — defeats coordinated tampering.
    2. **Explicit Sourcify/RPC cross-validation:** requires `sourcify.runtimeBytecode.onchainBytecode == historical RPC eth_getCode` byte-for-byte **before** applying any transformation offset, and requires Sourcify `immutable` transformation offsets to equal compiler `immutableReferences` offsets.
    3. **Pinned `(block_number, block_hash)` pairs** across all 3 windows (`75917691`, `75918691`, `75919691`) and **unique JSON-RPC request IDs** across all `12` calls.
  - `scripts/test_verify_aerodrome_reproduction_v3.py` — `5` tests incl. coordinated tampering (response + `expected_keccak256` altered together under `python -O`), wrong pinned block hash, duplicate request ID, Sourcify `onchainBytecode` mismatch, and valid normal/`-O` runs.
  - `reports/phase_0_8_0_2_6_11_anchored_reproduction_audit.json` (SHA-256 `0x49b6124237d3841818edf0b6f3673fa69ca033fd6cb4db2b514515e2b3c09b19`).
- **Verification Results:**
  - Python version: `3.15.2`
  - `python -O scripts/verify_aerodrome_reproduction_v3.py`: **`exit 0`** (`optimize=1`, `unique_ids=12`, `sc_eq_rpc=True`, `imm_eq=True`, `AerodromeV2: 183 = 119 imm + 64 cbor + 0 unexplained`, `AerodromeCL: 30 = 0 imm + 30 cbor + 0 unexplained`, `overall_status = LOCAL_REPRODUCTION_VERIFIED`).
  - `python scripts/test_verify_aerodrome_reproduction_v3.py -v`: **`exit 0`** (`5 / 5` passed in `11.069s`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 137 — Phase 0.8.0.2.6.12: Transformation Range Integrity & Independent Linux CI Validation (`v4`)
- **Preservation Note:** Existing `v1`/`v2`/`v3` verifier scripts, all prior reports (`0.8.0.2.6`–`0.8.0.2.6.11`), archive files, Rust/Solidity source code, and Steps 125–136 remain completely untouched.
- **Code & CI Commits:**
  - `ecccf1d`: added `scripts/verify_aerodrome_reproduction_v4.py`, `scripts/test_verify_aerodrome_reproduction_v4.py`, and `.github/workflows/aerodrome-reproduction-audit.yml`.
  - `fdcb0e2`: fixed two real cross-platform issues surfaced by Linux CI run `52143188453`: canonical LF SHA-256 anchors for the two manifest JSON files (`0x7fdbbf1b6f8cbe12139c6630d3230f0ded2dc8f2da574ad32008ff7e8216c400`, `0x64f74cd47db4a8db2e96b6c51ba872390f7d253ad38ff83187a9ed05ce8e94dd`) and `SVM_HOME="$HOME/.svm"` in bash.
- **Independent GitHub Actions CI Runs (`ubuntu-latest`):**
  - **`Aerodrome Reproduction Audit` (`52143368652`, commit `fdcb0e2`):** **`passed` in 14s** (job `161237262456`) — downloaded & SHA-256-verified official Linux `solc 0.8.19+commit.7dd6d404` (`0x7a5c1d3d...eb48`) and `solc 0.7.6+commit.7338295f` (`0xbd69ea85...a6bb`), executed `python -O scripts/verify_aerodrome_reproduction_v4.py`, and passed `python -O scripts/test_verify_aerodrome_reproduction_v4.py -v`.
  - **Main `CI` (`52143188400`, commit `ecccf1d`):** `Foundry Test Suite` passed (28s), `Rust Test Suite` passed (1m39s).
- **Hardened Validation Additions in `v4`:**
  - Strict transformation-reason allowlist: `{"immutable", "cborAuxdata"}` (rejects unexpected reasons, bad `type`, non-int offsets, missing ids).
  - Rejects duplicate `(reason, offset)` records and **overlapping ranges** across all `immutable` + `cborAuxdata` exclusions.
  - Compares complete normalized `(id, start, length)` immutable ranges (with exact multiplicity) **3 ways**: Sourcify `transformations`, Sourcify `runtimeBytecode.immutableReferences`, and local pinned `solc` `evm.deployedBytecode.immutableReferences`.
  - Explicitly documents that pinned `(block_number, block_hash)` pairs verify archived evidence against independently pinned identifiers (offline verifier, not live-node re-query).
- **Local Windows Audit Report:** `reports/phase_0_8_0_2_6_12_range_integrity_audit.json` (`exit 0`, `optimize=1`, `7/7` tests passed in `8.232s`, `AerodromeV2: 183 = 119 imm + 64 cbor + 0 unexplained`, `AerodromeCL: 30 = 0 imm + 30 cbor + 0 unexplained`, `3way_imm=True`, `no_overlap=True`, `overall_status = LOCAL_REPRODUCTION_VERIFIED`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection remains paused pending independent review.

---

### Step 138 — Phase 0.8.0.2.7: Master Validation Gate & Pre-Extended-Collection Readiness Summary
- **Preservation Note:** All prior `v1`–`v5` binaries, `v1`–`v4` verifier scripts, archive files, reports, and Steps 125–137 remain untouched. No Rust/Solidity execution code was modified.
- **Artifact:** `reports/phase_0_8_0_2_7_readiness_summary.json`
- **Verdict:** **`IDENTITY_AND_PARITY_GATES_PASSED_COLLECTION_AWAITING_USER_GO`**
- **Passed Gates:**
  - 500-block Stage A/B smoke benchmark (`phase_0_8_0_2_2_5_1_smoke_benchmark.json`).
  - Expanded registry (`8` verified tokens, `92` pools, `1,152` directional routes at snapshot `75919691`).
  - Second-provider quote agreement (`v3`): `48/48` exact-wei across `15/15` protocol combos.
  - Aerodrome fee-to-quote parity (`v4`): `18/18` exact-wei incl. `2` live dynamic-fee changes.
  - Pool identity (`v5`): `276/276` (`UniswapV3: 126/126` via canonical `22,142`-byte masked template + `27` `PUSH32` immutables).
  - Aerodrome V2 & CL local reproducible builds (`v4` offline verifier + Linux CI `52143368652` & main CI `52143368777`): `0` unexplained bytes, `3way_imm=True`, `no_overlap=True`, `LOCAL_REPRODUCTION_VERIFIED`.
- **Open Items Before Live Execution:**
  1. Extended historical Base Mainnet collection (recommended: 1-day / ~43,200-block pilot before 30-day / ~1.296M-block full run).
  2. Empirical gas measurements for unmeasured route families (`UniV2`, `AeroCL`, non-`WETH/USDC`) via Anvil fork.
  3. Empirical FX conversion for non-`WETH` borrow assets (`USDC`, `USDbC`, `DAI`, `cbBTC`).
  4. Positive net-profit evidence after actual L1+L2+flash+tax costs (`0` profitable candidates to date).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, extended collection remains paused pending user go-ahead.

---

### Step 139 — Phase 0.8.0.2.7.1: Corrected Readiness Summary (Zero Null Fields)
- **Preservation Note:** Original `reports/phase_0_8_0_2_7_readiness_summary.json` and Step 138 remain untouched.
- **Artifact:** `reports/phase_0_8_0_2_7_1_readiness_summary_corrected.json` (programmatically verified zero `null` fields).
- **Corrections:** Populated `smoke_benchmark_500_blocks` directly from `reports/phase_0_8_0_2_2_5_1_smoke_benchmark.json`: `status = VALIDATED_COMPLETE`, `from_block = 75867624`, `to_block = 75868124`, `block_count = 501`, `blocks_reconstructed = 500`, `historical_fees_ok = 3500`, `historical_fees_total = 3500`, `historical_fees_unavailable = 0`, `historical_fee_changes_detected = 476`, `historical_fee_coverage_bps = 10000`, `state_validation_matches = 16`, `predetermined_parity_exact_matches = 24`, `rpc_candidate_checks = 7`, `rpc_candidate_exact_matches = 7`. Added explicit `known_limitations` and `approved_next_sequence` (`0.8.0.2.8` → `0.8.0.2.9` → `0.8.0.2.10` → `0.8.0.2.11`).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection paused pending calibration and 1-day pilot.

---

### Step 140 — Phase 0.8.0.2.8: Route-Family Gas Calibration via Isolated Anvil Forks (Initial Run — Reverting Paths Only)
- **Code Commits:** `f37cc3e`, `7c61fb0` (`bot/src/bin/route_family_gas_calibration.rs`; canonical swap routers `UniV2: 0x4752...D24`, `UniV3: 0x2626...481`, `AeroV2: 0xcF77...E43`, `AeroCL: 0xBE6D...8a5`).
- **Report:** `reports/phase_0_8_0_2_8_route_family_gas_calibration.json` (isolated ephemeral Anvil `1.10.1` fork at snapshot block `75919691`, `evm_snapshot`/`evm_revert` around every tx, compiled `FlashArbExecutor.sol`, separate L1 signed EIP-1559 fee, L2 base fee, and Balancer flash fee).
- **Exact Outcome (Honest Classification):** **`diag_ok = 0 / 30`**, **`rev_ok = 30 / 30`**.
  - All `30/30` diagnostic transactions reverted (`status=0x0`) because pre-seeding `executor` before `executeArbitrageMulti` raised `balBefore`, so negative-spread routes still failed the final balance/profit guard (`balAfter >= balBefore + flashFee`), and `UniswapV3->*` on `AERO/USDC` hit `~1.885M` gas (near the `2M` cap, indicating mid-swap exhaustion on that pool).
  - Observed `diagnostic_full_path_seeded` **reverting** gas across all `15` protocol combos (`2` sizes each):
    - `UniswapV2->UniswapV3` (`WETH/wstETH`): `332,740`
    - `AerodromeCL->UniswapV2` (`USDC/USDbC`): `417,741`–`417,753`
    - `UniswapV2->AerodromeCL` (`WETH/cbBTC`): `445,642`–`448,442`
    - `AerodromeV2->UniswapV2` (`DAI/WETH`): `468,320`
    - `UniswapV2->AerodromeV2` (`WETH/cbETH`): `477,777`
    - `AerodromeV2->UniswapV3` (`USDbC/WETH`): `487,831`–`517,970`
    - `AerodromeCL->AerodromeV2` (`AERO/WETH`): `525,961`–`526,262`
    - `AerodromeV2->AerodromeCL` (`USDC/WETH`): `542,799`–`542,821`
    - `AerodromeCL->UniswapV3` (`USDC/cbBTC`): `638,482`–`824,227`
    - `AerodromeV2->AerodromeV2` (`DAI/USDC`): `643,857`–`643,869`
    - `AerodromeCL->AerodromeCL` (`AERO/USDC`): `1,216,243`–`1,216,255`
    - `UniswapV3->*` (`AERO/USDC`): `1,885,004`–`1,885,126` (near `2M` gas cap)
- **Classification & Follow-Up:** Classified as **`MEASURED_REVERTING_GAS_NOT_SUCCESSFUL_FULL_PATH`**. Next step (`0.8.0.2.8.1`) should decode exact revert reasons via `eth_call` and measure successful full-path execution gas (not reverting gas) before Phase `0.8.0.2.9` (FX & cost-model validation) and Phase `0.8.0.2.10` (1-day historical pilot).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection paused.

---

### Step 141 — Phase 0.8.0.2.8.1: Revert Diagnosis & Valid Successful-Path Full Execution Gas Calibration
- **Preservation Note:** Original `route_family_gas_calibration.rs`, `reports/phase_0_8_0_2_8_route_family_gas_calibration.json`, and Steps 125–140 remain untouched.
- **Code Commit:** `4539825` (`bot/src/bin/route_family_gas_diag_v2.rs`; CI run `52153015196` passed: `Rust Test Suite` in 1m27s, `Foundry Test Suite` in 27s).
- **Report:** `reports/phase_0_8_0_2_8_1_revert_and_successful_gas_calibration.json`
- **1. Balancer Flash-Loan Fee Proven Directly at Block `75919691` (`0x4ce09083...`):**
  - `Vault.getProtocolFeesCollector()` (`0xd2946c2b`) → `0xce88686553686da562ce7cea497ce749da109f9f`.
  - `Collector.getFlashLoanFeePercentage()` (`0xd877845c`) → **`0` (`0x0000...0000`, genuinely `0%` on Base Mainnet)**.
- **2. Exact Decoded Revert Reasons (`15 / 15` Unmodified Historical State via `eth_call`):**
  - **`{"Unprofitable trade": 15}`** — every single one of the `15` route families reached `FlashArbExecutor.sol`'s final balance/profit guard cleanly.
- **3. Genuinely Successful (`status=0x1`, `executor` balance = `0`, `minOnChainProfit = 1`, positive profit delta!) Full-Path Gas (`7 / 15` Combos, `USDC/WETH`, `borrow=WETH`):**
  - `UniswapV2->UniswapV3`: **`324,301`** gas (delta `+475,070,349,444,755` wei)
  - `AerodromeV2->UniswapV2`: **`382,081`** gas (delta `+1,482,919,636,418,322` wei)
  - `AerodromeV2->UniswapV3`: **`385,521`** gas (delta `+1,502,933,438,468,274` wei)
  - `UniswapV2->AerodromeV2`: **`386,202`** gas (delta `+459,449,934,074,645` wei)
  - `UniswapV2->AerodromeCL`: **`421,546`** gas (delta `+471,421,899,507,987` wei)
  - `AerodromeV2->AerodromeV2`: **`448,671`** gas (delta `+1,490,126,158,813,820` wei)
  - `AerodromeV2->AerodromeCL`: **`492,798`** gas (delta `+1,496,009,126,958,936` wei)
  - The remaining `8` combos (`AerodromeCL->*`, `UniswapV3->*`) had `whale_imbalance_applied = False` (whale swap reverted or timed out inside the ephemeral fork on CL pools); not counted as arb failures or successes.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 30-day collection paused pending Phase `0.8.0.2.9` (FX & cost model) and Phase `0.8.0.2.10` (1-day pilot).

---

### Step 142 — Phase 0.8.0.2.9: Generic Block-Specific FX Evidence & Cost-Model Validation
- **Branch:** `feat/phase-0-8-0-2-9-fx-cost-model` (separate branch; `main` untouched).
- **Code Commit:** `5fac0e2` (`crates/shared/src/fx_evidence.rs`, `crates/shared/src/lib.rs`, `bot/src/bin/phase_0_8_0_2_9_fx_validation.rs`; zero breaking changes to `historical_replay.rs`, `tx_cost.rs`, `tax.rs`, or `exact_execution_cost_validation.rs`).
- **Local Verification:** `cargo fmt --all -- --check` passed; `cargo test --package shared fx_evidence --locked --offline`: `3 / 3` passed; `cargo build --release --locked --offline --bin phase_0_8_0_2_9_fx_validation`: passed with zero warnings.
- **Report:** `reports/phase_0_8_0_2_9_fx_cost_validation.json` (Base Mainnet snapshot block `75919691`, `0x4ce09083...`).
- **Live Results Across All `5` Borrowable Assets (`verified = 4/5`, `failed_closed = 1/5`):**
  - **`WETH` (18 dec): `VERIFIED`** — exact `1:1` identity (`1e18`), example cost `2,108,937,094,229` wei.
  - **`USDC` (6 dec): `VERIFIED`** — `4` independent pools, dispersion `136` bps, max intra-pool impact `0` bps, example cost `3,355` raw USDC (`ceil`).
  - **`USDbC` (6 dec): `VERIFIED`** — `3` independent pools, dispersion `39` bps, max intra-pool impact `191` bps, example cost `3,346` raw USDbC (`ceil`).
  - **`cbBTC` (8 dec): `VERIFIED`** — `4` independent pools, dispersion `127` bps, max intra-pool impact `38` bps, example cost `7` sats (`ceil`).
  - **`DAI` (18 dec): `FAILED_CLOSED`** (`InsufficientPools { got: 0, required: 2 }`) — all `4` `DAI/WETH` pools quoted `8/8`, and all exceeded the `200 bps` intra-pool impact ceiling at `0.01`/`0.05 WETH` probe size (shallow `DAI/WETH` liquidity on Base). Future follow-up: two-hop `DAI/USDC × USDC/WETH` derivation with explicit path provenance.
- **Cost Provenance Disclosure:** Example cost conversions use `CostProvenance::HypotheticalScenario` (`421,546` L2 gas at block `baseFee` + `1,207,094,229` wei example L1 fee); not actual executed trade costs.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, 1-day pilot and 30-day collection remain paused pending independent review.

---

### Step 143 — Phase 0.8.0.2.9.1: Wrapped-Native Identity Binding, Conservative Max Rate & Pool Diagnostics
- **Branch:** `feat/phase-0-8-0-2-9-fx-cost-model` (not merged to `main`).
- **Preservation Note:** Original `reports/phase_0_8_0_2_9_fx_cost_validation.json` and Step 142 remain untouched.
- **Code Commit:** `55a1963` (`crates/shared/src/fx_evidence.rs`, `bot/src/bin/phase_0_8_0_2_9_fx_validation.rs`).
- **Fixes Applied:**
  1. `convert_eth_wei_to_token_raw_checked` now requires explicit `expected_wrapped_native: &AssetIdentity`, validates `fx.base_asset == *expected_wrapped_native` (exact address, chain, decimals — not just `18` decimals), and restricts `IdentityOneToOne` strictly to `expected_target == expected_wrapped_native` (rejecting `DAI` identity and arbitrary 18-dec base assets).
  2. Added `conservative_max_quote_raw_per_whole_base` (highest accepted pool rate) on `BlockFxRate` and `converted_token_raw_conservative_max` on `ConvertedCost` alongside the median ceiling conversion.
  3. Added per-pool `pool_diagnostics` capturing exact `small_out_raw`, `large_out_raw`, `intra_pool_impact_bps`, `accepted`, and `rejection_reason`.
  4. Added explicit `rpc_chain_id_verified == 8453` and `registry_chain_id_verified == 8453` checks before accepting the snapshot.
- **Report:** `reports/phase_0_8_0_2_9_1_fx_cost_validation_corrected.json` (Base Mainnet snapshot `75919691`, `0x4ce09083...`).
  - `WETH`: `VERIFIED` (`med=2,108,937,094,229` == `max=2,108,937,094,229` wei).
  - `USDC`: `VERIFIED` (`med=3,355` vs `max=3,357` raw USDC).
  - `USDbC`: `VERIFIED` (`med=3,346` vs `max=3,355` raw USDbC).
  - `cbBTC`: `VERIFIED` (`med=7` vs `max=7` sats).
  - `DAI`: `FAILED_CLOSED` (`InsufficientPools { got: 0, required: 2 }`): all `4` `DAI/WETH` pools rejected for `INTRA_POOL_IMPACT_EXCEEDED`: `0x7518...590` (`7,655` bps), `0x93e8...8f5` (`628` bps), `0xdcf8...4ef` (`5,299` bps), `0x48ad...8af` (`7,108` bps).
- **Local Verification:** `cargo fmt --all -- --check` passed; `cargo test --package shared fx_evidence --locked --offline`: `3 / 3` passed; `cargo build --release --locked --offline --bin phase_0_8_0_2_9_fx_validation`: passed with zero warnings.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, branch unmerged pending independent review.

---

### Step 144 — Phase 0.8.0.2.9.2: Conservative Max Rate Across All Accepted Pool Samples
- **Branch:** `feat/phase-0-8-0-2-9-fx-cost-model` (not merged to `main`).
- **Preservation Note:** Original `reports/phase_0_8_0_2_9_fx_cost_validation.json`, `reports/phase_0_8_0_2_9_1_fx_cost_validation_corrected.json`, Steps 142–143, and unrelated working-tree files remain untouched.
- **Code Commit:** `696fe0c` (`crates/shared/src/fx_evidence.rs`).
- **Defect Fixed:** Previously `derive_block_fx_rate()` derived `conservative_max_quote_raw_per_whole_base` from `selected_rates`, which only contained each pool's smallest-input sample (`samples[0].1`). Now it computes `samples.iter().map(|(_, rate)| *rate).max()` per pool and takes the maximum across all accepted pools.
- **Median Rule Preserved:** `quote_raw_per_whole_base` (central median) and `cross_pool_dispersion_bps` continue to use each pool's smallest-input accepted sample deterministically (sorted by `(amount_in, rate)`), now explicitly documented.
- **Regression Test Added:** `test_conservative_max_rate_selects_highest_sample_for_both_orderings` covers:
  - Case A: larger input yields higher rate (`2030` vs `2000`) -> median `2005`, conservative max `2030`, conservative cost `>=` median cost.
  - Case B: smaller input yields higher rate (`2030` vs `2000`) -> median `2020`, conservative max `2030`, conservative cost `>=` median cost.
- **Local Verification:** `cargo fmt --all -- --check` passed (`exit 0`); `cargo test --workspace --locked`: `212 passed, 0 failed` (incl. `4/4` `fx_evidence::tests`); `cargo build --release --locked --bin phase_0_8_0_2_9_fx_validation`: passed (`exit 0`).
- **CI Note:** `.github/workflows/ci.yml` triggers only on `push` / `pull_request` to `main`; no feature-branch CI run was triggered for `696fe0c`.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, branch unmerged pending independent review.

---

### Step 145 — Phase 0.8.0.2.10: Multi-Block Historical FX Validation (Base Mainnet)
- **Branch / Draft PR:** `feat/phase-0-8-0-2-9-fx-cost-model` (Draft PR `#1`, unmerged).
- **Prior Draft PR CI Verified:** Run `52231760106` passed on `10362f7` (`Rust Test Suite`: passed in 1m20s; `Foundry Test Suite`: passed in 10m22s).
- **Code Commit:** `2854955` (`bot/src/bin/phase_0_8_0_2_10_multiblock_fx_validation.rs`).
- **Report:** `reports/phase_0_8_0_2_10_multiblock_fx_validation.json` (5 historical Base Mainnet blocks: `75915691`, `75916691`, `75917691`, `75918691`, `75919691`; `rpc_chain_id_verified = 8453` at every block; pinned hashes matched for `75917691`, `75918691`, `75919691`; `all_offline_replays_verified = true`).
- **No-Interpolation Guarantee:** Each block is independently verified and replayed from its own recorded `FxPoolQuote` evidence. Zero stale carry-forward or interpolation.
- **Cross-Block Asset Stability Summary:**
  - `WETH`: `5/5`, `STABLE_VERIFIED`, drift `0` bps, max conservative spread `0` bps, replay `5/5`.
  - `USDC`: `5/5`, `STABLE_VERIFIED`, drift `26` bps (`1,590,571,500`–`1,594,858,650`), max conservative spread `20` bps, max intra-pool impact `0` bps, max cross-pool dispersion `176` bps, pools `4/4` (`5/5` each), replay `5/5`.
  - `cbBTC`: `5/5`, `STABLE_VERIFIED`, drift `5` bps (`3,182,800`–`3,184,550`), max conservative spread `45` bps, max intra-pool impact `46` bps, max cross-pool dispersion `140` bps, pools `4/4` (`5/5` each), replay `5/5`.
  - `USDbC`: `5/5`, `STABLE_VERIFIED`, drift `30` bps (`1,586,430,000`–`1,591,330,200`), max conservative spread `38` bps, max intra-pool impact `191` bps, max cross-pool dispersion `76` bps, pools `3/4` (`5/5` each; `0xe584...009d` rejected `0/5`), replay `5/5`.
  - `DAI`: `0/5`, `UNAVAILABLE_FAILED_CLOSED`, all `4` `DAI/WETH` pools rejected `0/5` across all 5 blocks.
- **Local Verification:** `cargo fmt --all -- --check` passed (`exit 0`); `cargo test --bin phase_0_8_0_2_10_multiblock_fx_validation --locked`: `3/3` passed (stale block, wrong hash, missing/zero/bad-provenance, quote-reordering determinism, stability classification); `cargo build --release --locked --bin phase_0_8_0_2_10_multiblock_fx_validation`: passed (`exit 0`, zero binary warnings).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, no collection pilot started.

---

### Step 146 — Phase 0.8.0.2.10.1: Full-Struct Offline Replay Equality & Explicit Heuristic Disclosures
- **Branch / Draft PR:** `feat/phase-0-8-0-2-9-fx-cost-model` (Draft PR `#1`, unmerged).
- **Preservation Note:** Original `reports/phase_0_8_0_2_10_multiblock_fx_validation.json` and Steps 142–145 remain untouched.
- **Code Commit:** `6751119` (`bot/src/bin/phase_0_8_0_2_10_multiblock_fx_validation.rs`).
- **Fixes Applied:**
  1. `verify_offline_replay()` now checks exact full-struct equality (`replayed == *recorded_fx`) across **every** field of `BlockFxRate` (`chain_id`, `block_number`, `block_hash`, `base_asset`, `quote_asset`, `direction`, `quote_raw_per_whole_base`, `conservative_max_quote_raw_per_whole_base`, `source_pools`, `pool_rates_sorted`, `intra_pool_max_impact_bps`, `cross_pool_dispersion_bps`, `method`).
  2. Renamed report flag from `all_offline_replays_verified` to `all_offline_replays_full_struct_verified`.
  3. Added `test_offline_replay_rejects_any_field_mismatch` verifying `Ok(false)` on mutations to `block_hash`, `base_asset.address`, `quote_asset.symbol`, `direction`, `intra_pool_max_impact_bps`, `pool_rates_sorted`, and `method`.
  4. Explicitly disclosed in `stability_policy` that the `500 bps` threshold over `5` closely spaced blocks (~2.2 hours) is a short-window heuristic, not a market-wide stability guarantee across days/liquidity regimes.
  5. Added `price_source_independence_note` explicitly distinguishing separate pool contracts (e.g., multiple UniV3 fee tiers) from genuinely independent price sources (external oracles / separate venues).
- **Report:** `reports/phase_0_8_0_2_10_1_multiblock_fx_validation_corrected.json` (`blocks=5/5`, `all_offline_replays_full_struct_verified=true`, `WETH`/`USDC`/`cbBTC`/`USDbC` `5/5`, `DAI` `0/5` `UNAVAILABLE_FAILED_CLOSED`).
- **Local Verification:** `cargo fmt --all -- --check` passed (`exit 0`); `cargo test --bin phase_0_8_0_2_10_multiblock_fx_validation --locked`: `4/4` passed; `cargo build --release --locked --bin phase_0_8_0_2_10_multiblock_fx_validation`: passed (`exit 0`, zero binary warnings).
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, no collection pilot started.

---

### Step 147 — Phase 0.8.0.2.11: 13-Field Replay Coverage & 7-Day Historical FX Evidence
- **Branch / Draft PR:** `feat/phase-0-8-0-2-9-fx-cost-model` (Draft PR `#1`, unmerged).
- **Prior CI Verified:** Run `52237438198` passed on `09ec8eb` (`Rust Test Suite`: 1m43s; `Foundry Test Suite`: 22s).
- **Code Commit:** `fcb4f4b` (`bot/src/bin/phase_0_8_0_2_10_multiblock_fx_validation.rs`) — expanded `test_offline_replay_rejects_any_field_mismatch` to mutate all **13** fields of `BlockFxRate` (`chain_id`, `block_number`, `block_hash`, `base_asset`, `quote_asset`, `direction`, `quote_raw_per_whole_base`, `conservative_max_quote_raw_per_whole_base`, `source_pools`, `pool_rates_sorted`, `intra_pool_max_impact_bps`, `cross_pool_dispersion_bps`, `method`) and corrected block-time comment (`0.2s/block` on Base, meaning the prior 4,000-block `0.8.0.2.10` window was ~13.3 minutes, not ~2.2 hours).
- **Report:** `reports/phase_0_8_0_2_11_7day_fx_evidence.json` — **8 daily Base Mainnet blocks** spaced exactly `432,000` blocks (`86,400s` = 24h) apart, spanning **7 full calendar days** (`72895691` on `2026-12-20 12:25:13 UTC` through `75919691` on `2026-12-27 12:25:13 UTC`). `rpc_chain_id_verified = 8453` at every block; `75919691` pinned hash matched; `all_offline_replays_full_struct_verified = true` (`32/32` verified `(block, asset)` pairs).
- **7-Day Asset Results:**
  - `WETH`: `8/8`, `STABLE_VERIFIED`, drift `0` bps, spread `0` bps, replay `8/8`.
  - `USDC`: `8/8`, `VOLATILE_OR_DISPERSED` (real ETH price drift `945` bps: `1,467.55`–`1,606.32`), max conservative spread `29` bps, max intra-pool impact `0` bps, max cross-pool dispersion `139` bps, all `4` pools accepted `8/8`, replay `8/8`.
  - `cbBTC`: `8/8`, `STABLE_VERIFIED` (drift `472` bps: `3,177,700`–`3,327,900`), max conservative spread `56` bps, max intra-pool impact `125` bps, max cross-pool dispersion `167` bps; pool `0x4c1e...b5aa` accepted `6/8` (others `8/8`), replay `8/8`.
  - `USDbC`: `8/8`, `VOLATILE_OR_DISPERSED` (drift `940` bps: `1,464.37`–`1,602.08`), max conservative spread `48` bps, max intra-pool impact `193` bps, max cross-pool dispersion `97` bps; `0x3b80...1fd5` accepted `5/8`, `0xe584...009d` rejected `0/8` (others `8/8`), replay `8/8`.
  - `DAI`: `0/8`, `UNAVAILABLE_FAILED_CLOSED`, all `4` `DAI/WETH` pools rejected `0/8` across all 8 days.
- **Note on Drift vs. Measurement Consistency:** The `945`/`940` bps cross-block drift for `USDC`/`USDbC` reflects real 7-day ETH/USD price movement, while within-block conservative-over-median spread stayed `<= 56` bps across all verified assets and days. Pool acceptance variability (`0x4c1e...b5aa`: `6/8`, `0x3b80...1fd5`: `5/8`) confirms why per-block pool screening is mandatory.
- **Local Verification:** `cargo fmt --all -- --check` passed (`exit 0`); `cargo test --bin phase_0_8_0_2_10_multiblock_fx_validation --locked`: `4/4` passed; `cargo build --release --locked --bin phase_0_8_0_2_10_multiblock_fx_validation`: passed (`exit 0`); live 8-block run: `RUN_EXIT=0`.
- **Safety State:** `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting, no collection pilot started.
