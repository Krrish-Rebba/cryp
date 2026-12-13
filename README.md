# cryp — L2 Flash Loan Arbitrage & VDA Tax Logger (Rust + Solidity)

Private repository implementing the L2 Flash Loan Arbitrage Execution Architecture from `m.pdf`:

## Architecture

1. **On-Chain Smart Contract (`contracts/src/FlashLoanArbitrage.sol`)**
   - Generalized Aave V3 `FlashLoanSimpleReceiverBase` receiver.
   - Accepts dynamic parameters (`routerA`, `routerB`, `tokenOut`, `minProfit`) via `executeArbitrage(...)` calldata so no new contract is deployed per trade.
   - Enforces `msg.sender == address(POOL)` and `initiator == address(this)` inside `executeOperation(...)`.
   - Performs an **atomic 50/50 treasury split** on net trade profit (`assetReceived - (amount + premium)`): transfers 50% to `savingsWallet` and retains 50% in the contract as operating capital in the same transaction.

2. **Off-Chain Deterministic Bot (`bot/`)**
   - **`scanner.rs`**: Polls two Uniswap V2-compatible routers (`getAmountsOut`), runs `eth_estimateGas` / simulation against `FlashLoanArbitrage.executeArbitrage`, and submits with a 20% gas limit buffer only when post-tax net profit exceeds `MIN_POST_TAX_PROFIT_WEI`.
   - **`tax.rs`**: Implements Indian Income-tax Act 2025 VDA rules (`30% + 4% cess = 31.2%` on gross swap gain with zero deductions for flash loan fee or gas, plus `1% TDS` tracking).
   - **`logger.rs`**: Records every executed transaction hash, block number, token amounts, INR conversion rate, tax liability, and post-tax net profit to local SQLite (`trades.db`) and CSV (`trades_vda.csv`).

## Setup & Local Fork Testing

1. **Copy environment template:**
   ```powershell
   Copy-Item .env.example .env
   ```
2. **Start a local L2 fork with Foundry (`anvil`):**
   ```powershell
   anvil --fork-url <YOUR_ARBITRUM_OR_BASE_RPC_URL>
   ```
3. **Compile & Test Solidity Contracts:**
   ```powershell
   cd contracts
   npm install
   forge test -vv
   ```
4. **Build & Run Rust Bot:**
   ```powershell
   cd bot
   cargo test
   cargo run --release
   ```
