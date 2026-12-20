# cryp — L2 Flash Loan Arbitrage & Indian VDA Tax Compliance Engine (Rust + Solidity)

`cryp` is an atomic Layer-2 (**Base Mainnet**) flash-loan arbitrage pipeline built in **Rust** (`alloy` + `tokio`) and **Solidity (`^0.8.20`)**. It scans live cross-DEX liquidity pools, filters opportunities through exact **Indian Virtual Digital Asset (VDA) tax equations**, simulates profitability, and records every trade to an auditable SQLite + CSV ledger—all using **100% free-forever public RPC/on-chain infrastructure**.

---

## Why `cryp`?

1. **Flash-Loan Capital Efficiency (Not Risk-Free):**
   - Borrows working capital atomically from **Balancer V2 Vault** (`0%` flash-loan protocol fee on Base) and repays within the same transaction.
   - If an arbitrage path is not profitable after swap fees and `minOnChainProfit`, the transaction reverts on-chain so borrowed principal is not lost—though **reverted transactions still burn L2 + L1 gas**, which is tracked as a loss in the ledger and factored into the Expected-Value (EV) filter.
2. **Built-In Indian VDA Tax Math (Income-tax Act 2025):**
   - Naive bots count gross spread minus gas as profit—which loses money under Indian VDA tax rules where **gas fees, DEX swap fees, and flash-loan fees are non-deductible**.
   - `cryp` enforces the exact post-tax formula before approving any trade:
     $$\text{Tax} = 0.312 \times \max(0, \text{Gross Gain}_{\text{INR}}) \quad (30\% \text{ VDA tax} + 4\% \text{ Cess})$$
     $$\text{True Net Profit}_{\text{INR}} = \text{Gross Gain}_{\text{INR}} - \text{Tax} - \text{Gas Cost}_{\text{INR}} - \text{Flash Fee}_{\text{INR}}$$
   - Tracks cumulative swap turnover for the **1% TDS (`₹50,000` annual threshold)** and exports audit-ready records to `trades.db` and `trades_vda.csv`.
3. **Free-Forever Infrastructure & Paper-Trading First:**
   - Batches hundreds of on-chain quotes into a few `Multicall3` (`aggregate3`) calls over free public Base RPCs (`https://mainnet.base.org`), with optional WebSocket `newHeads` support.
   - Defaults to `DRY_RUN=true` so you can validate live market spreads, gas costs, and shadow PnL in real time without spending real ETH.

---

## Architecture & How It Works

```text
┌─────────────────────┐      ┌──────────────────────┐      ┌─────────────────────┐      ┌─────────────────────┐
│  Worker 1:          │      │  Worker 2:           │      │  Worker 3:          │      │  Worker 4:          │
│  discovery          │─────▶│  monitor             │─────▶│  simulator          │─────▶│  executor           │
│                     │      │                      │      │                     │      │                     │
│ • Resolves 10 Base  │      │ • Batches Multicall3 │      │ • Computes 31.2%    │      │ • Gas & revert      │
│   pairs on V2/CL    │      │   quotes across V2,  │      │   VDA tax + gas     │      │   circuit breakers  │
│ • Optional factory  │      │   V3, AeroV2 &       │      │ • Enforces          │      │ • DRY_RUN shadow or │
│   long-tail scan    │      │   Aerodrome CL       │      │   MIN_NET_PROFIT_INR│      │   live tx execution │
└─────────────────────┘      └──────────────────────┘      └─────────────────────┘      └──────────┬──────────┘
                                                                                                     │
                                                                                                     ▼
                                                                                       ┌─────────────────────────┐
                                                                                       │ trades.db /             │
                                                                                       │ trades_vda.csv          │
                                                                                       │ (SQLite + CSV VDA log)  │
                                                                                       └─────────────────────────┘
```

### 1. On-Chain Contract (`contracts/src/FlashArbExecutor.sol`)
- Implements Balancer V2's `IFlashLoanRecipient` (`receiveFlashLoan`).
- Supports multi-DEX routing via `SwapLeg` structs across:
  - `UniswapV2` (`swapExactTokensForTokens`)
  - `UniswapV3` (`SwapRouter02.exactInputSingle`)
  - `AerodromeV2` (`Route[]` swaps)
  - `AerodromeCL` (Slipstream `exactInputSingle` with `tickSpacing`)
- Enforces `onlyOwner`, `msg.sender == balancerVault`, and an on-chain `minProfit` guard.
- Supports conditional `sweepThreshold`: profits above the threshold split **50/50** to `savingsWallet`; smaller profits remain in-contract to compound gas/operating capital.

### 2. Rust Workspace (`Cargo.toml`)
| Crate | Responsibility |
| :--- | :--- |
| `crates/shared` | Environment config (`SystemConfig`), Indian VDA tax math (`tax.rs`), SQLite/CSV ledger (`ledger.rs`), and shared types (`types.rs`). |
| `crates/discovery` | Verifies active cross-DEX pairs for configured `TARGET_TOKENS` (`USDC`, `BRETT`, `DEGEN`, `TOSHI`, `AERO`, `cbBTC`, `VIRTUAL`, `AIXBT`, `MORPHO`, `WELL`). |
| `crates/monitor` | Runs batched `IMulticall3.aggregate3` quoting (chunks of `80`, `Semaphore(4)` concurrency) across Uniswap V2, BaseSwap, Uniswap V3 (`100` = `0.01%` / `1 bp`, `500` = `0.05%` / `5 bps`, `3000` = `0.30%` / `30 bps`), Aerodrome V2 (`stable: false/true`), and Aerodrome Slipstream CL (`tickSpacing` `1`, `50`, `100`, `200`). |
| `crates/simulator` | Evaluates `ArbitrageSignal` candidates against `MIN_NET_PROFIT_INR`, `ETH_INR_RATE`, and gas cost (`eth_estimateGas` in live mode). |
| `crates/executor` | Checks `MAX_GAS_GWEI` and `MAX_DAILY_REVERTS` circuit breakers; logs `SHADOW_*` paper trades when `DRY_RUN=true` or submits `executeArbitrageMulti` when `DRY_RUN=false`. |
| `bot/` | `cryp-arb-bot` binary orchestrating all 4 workers via `tokio::sync::mpsc`. |

---

## Verified Base Mainnet Contracts Used

| Protocol / Asset | Address |
| :--- | :--- |
| **WETH** | `0x4200000000000000000000000000000000000006` |
| **Balancer V2 Vault** | `0xBA12222222228d8Ba445958a75a0704d566BF2C8` |
| **Multicall3** | `0xcA11bde05977b3631167028862bE2a173976CA11` |
| **Uniswap V3 QuoterV2** | `0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a` |
| **Uniswap V3 SwapRouter02** | `0x2626664c2603336E57B271c5C0b26F421741e481` |
| **Aerodrome V2 Router / Factory** | `0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43` / `0x420DD381b31aEf6683db6B902084cB0FFECe40Da` |
| **Aerodrome Slipstream CL Quoter / Router** | `0x254cF9E1E6e233aa1AC962CB9B05b2cfeAaE15b0` / `0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5` |
| **Uniswap V2 Router / Factory** | `0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24` / `0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6` |
| **BaseSwap Router / Factory** | `0x327Df1E6de05895d2ab08513aaDD9313Fe505d86` / `0xFDa619b6d20975be80A10332cD39b9a4b0FAa8BB` |

---

## Setup & Running

### Prerequisites
- **Rust** (`cargo` / `rustc`)
- **Foundry** (`forge`, `cast`, `anvil`) and/or `solc 0.8.20` (only needed if modifying/deploying Solidity contracts)

### 1. Configure Environment
```powershell
Copy-Item .env.example .env
```
Edit `.env` to set your `RPC_URL` (defaults to `https://mainnet.base.org` in live paper mode or `http://127.0.0.1:8545` for Anvil).  
> **Security Note:** `.env` is gitignored. Never commit real private keys or API keys. Leave `DRY_RUN=true` for paper testing.

### 2. Run Tests & Build Release Binary
```powershell
cargo test --workspace
cargo build --release --workspace
```
*(If working offline with cached crates, append `--offline`.)*

### 3. Start Paper Trading
```powershell
.\target\release\cryp-arb-bot.exe
```
Watch live `Monitor HTTP heartbeat` logs, simulated trade approvals (`Simulator approved trade`), and cumulative shadow PnL / tax reserves in `trades.db` and `trades_vda.csv`.

### 4. Local Anvil Fork & Contract Compilation (Optional)
```powershell
# Fork Base Mainnet locally
anvil --fork-url https://mainnet.base.org

# Compile FlashArbExecutor.sol (from contracts/)
cd contracts
forge build
```

---

## Disclaimer
This project is provided for research, paper-testing, and educational purposes. Always verify contract addresses, gas caps (`MAX_GAS_GWEI`), revert circuit breakers (`MAX_DAILY_REVERTS`), and local tax compliance before deploying or running with `DRY_RUN=false`.
