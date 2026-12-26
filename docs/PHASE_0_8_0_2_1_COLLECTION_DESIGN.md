# CRYP — Phase 0.8.0.2.1: Extended Historical Base Mainnet Collection Design

**Status:** Design & Implementation Plan Only (No extended collection started; `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 deployed capital, no live broadcasting).  
**Base Commit:** `c57ae0f0c3c7b255866253568124debc814796d5` (Phase 0.8.0.1.3.1 closed).

---

## 1. Verified Description of Current Collection & Replay Architecture

Inspected files:
- `bot/src/bin/phase_0_8_research.rs`
- `crates/shared/src/historical_replay.rs`
- `crates/shared/src/opportunity_verifier.rs`
- `crates/shared/src/pool_state.rs`

Current pipeline:
1. **Universe Discovery (`discover_and_validate_pools`):** Queries 4 Base DEX factories at `baseline_block` (Uniswap V2, Aerodrome V2 `stable=false/true`, Uniswap V3 `[100, 500, 3000, 10000]`, Aerodrome Slipstream CL `[1, 50, 100, 200, 2000]`), fetches on-chain `PoolId` metadata and baseline `ProtocolPoolState` (including full CL bitmap/tick maps via `fetch_pool_state_at_block`), and validates token pair + liquidity/tick completeness. In `task-4433` (`75097218..=75097221`), this validated **12 pools** (`0` excluded), generating **264 directional routes** (`132` `WETH->USDC`, `132` `USDC->WETH`) × **4 loan sizes** (`0.01, 0.05, 0.10, 0.50 WETH`; `25, 100, 500, 1500 USDC`).
2. **Per-Block Collection (`main` in `phase_0_8_research.rs`):** For each block `b` in `(from_block + 1)..=to_block`, fetches header, `eth_getLogs` (chunked at `<= 10` addresses per filter for PublicNode), `GasPriceOracle.getL1Fee` (452-byte `0xaa` scenario calldata), `BalancerV2` `getProtocolFeesCollector()` + `getFlashLoanFeePercentage()`, and quotes every `(route, loan_size)` sequentially via `quote_leg_at_block()` (except `UniswapV2`, which uses local `quote_v2_constant_product_out()`).
3. **Conservative Replay (`replay_historical_dataset_with_route_loans`):** Replays `ConservativeNextBlock(obs=b, exec=b+1)` against `PoolStateStore`, using `ExactBlockRpcQuoter` quotes (or local V2 math), per-block Balancer financing evidence, and median fee-inclusive executable-quote USDC/ETH conversion (`>= 2` validated pools, `<= 200 bps` intra-pool impact, `<= 500 bps` cross-pool dispersion).

---

## 2. Exact Explanation of the `task-4433` Sequential RPC Bottleneck

In `task-4433` (`75097218..=75097221` on `https://base-rpc.publicnode.com`):
- `block_75097219` completed at `20:41:17` IST; `block_75097220` completed at `20:58:32` IST (**~17 minutes per block**; `49m10s` total for 3 execution blocks).
- **Why:**
  1. **Sequential Leg 2 Explosion:** While Leg 1 is cached per `(pool, token_in, loan_wei)` (`~80` non-UniV2 Leg 1 quotes/block), Leg 2 input `l1_out` differs for every Leg 1 pool, producing `~1,000` distinct Leg 2 `(pool, token_in, l1_out)` quotes per block.
  2. **3 RPC Calls per `quote_leg_at_block()`:** In `crates/shared/src/opportunity_verifier.rs` (lines 885–975), every `quote_leg_at_block()` first calls `verify_leg_pool_deployment_at_block()` (`quoter.factory()` + `factory.getPool()` = **2 `eth_call`s**), then calls the quoter/router (**1 `eth_call`**) = **3 sequential `eth_call`s per quote** (~3,240 `eth_call`s/block).
  3. **Impossibility at 30 Days:** Over ~1,296,000 blocks (30 days at ~2s/block), repeating `~3,240` sequential `eth_call`s/block would require `~4.2 billion` RPC calls (~41.9 years).

### Critical Codebase Capability Gap (Verified by Source Inspection)
**Current code CANNOT yet run Stage B local candidate prefiltering for non-UniV2 pools:**
- `crates/shared/src/historical_replay.rs:841` (`quote_v2_constant_product_out`) only supports `ProtocolPoolState::UniswapV2`.
- `ProtocolPoolState::AerodromeV2` stores `reserve0, reserve1`, and `PoolId` stores `stable: Option<bool>`, but **no local `quote_aerodrome_v2_out()` function exists** (volatile vs stable `x^3 y + y^3 x = k` curve).
- `ProtocolPoolState::UniswapV3` and `AerodromeCL` store `sqrt_price_x96, tick, liquidity, tick_spacing, ticks`, and `pool_state.rs:1531` provides `simulate_cl_liquidity_at_tick()`, but **no local multi-tick CL swap simulator (`quote_cl_exact_input_single`) exists in `crates/shared/`**.
- **Required Before 0.8.0.2.2:** Implement a read-only local prefilter quoter in `crates/shared/` for `AerodromeV2`, `UniswapV3`, and `AerodromeCL` (using reconstructed `PoolStateStore`), strictly labelled as **prefilter-only** and never substituted for `ExactBlockRpcQuoter` verification.

---

## 3. Dynamically Resolved 30-Day Target-Range Procedure

1. Query `eth_chainId` and assert `8453` (Base Mainnet).
2. Query latest canonical block number `head_num`.
3. Select `to_block = head_num - FINALITY_SAFETY_MARGIN` (use `FINALITY_SAFETY_MARGIN = 64` blocks, ~2 minutes behind head, avoiding tip reorgs).
4. Fetch `to_blk = eth_getBlockByNumber(to_block, false)` and record `to_block_hash` and `to_ts = to_blk.timestamp`.
5. Compute `target_from_ts = to_ts - 30 * 86_400` (`2,592,000` seconds).
6. Binary-search `from_block` in `[0, to_block]` via `eth_getBlockByNumber` (~21 RPC calls) to find the **greatest block number whose `timestamp <= target_from_ts`**.
7. Record `from_block`, `from_block_hash`, `from_ts`, `to_block`, `to_block_hash`, `to_ts`, and `expected_execution_blocks = to_block - from_block`.

*Observed Provider Check (`2026-12-26`):* On `https://base-rpc.publicnode.com`, `head = 75552061`, `head - 1_296_000 = 74256061`: `eth_getBlockByNumber` (`old_block_ok = true`, `old_block_ts = 1798041587`) and historical `eth_call` (`old_eth_call_ok = true`) both succeeded.

---

## 4. Stage A — Contiguous Market-State Collection Design

1. **Baseline Snapshot (`from_block`):** Run `discover_and_validate_pools(from_block)` and persist `CheckpointBaseline` with full `CollectionConfigSnapshot` + `config_fingerprint` (`keccak256`).
2. **Contiguous Headers (`(from_block + 1)..=to_block`):** Fetch headers in JSON-RPC batches (e.g., 50–100 `eth_getBlockByNumber(..., false)` calls/batch) with bounded concurrency (`4–8` in-flight batches). Validate strict `block_number == prev + 1` and `parent_hash == prev.hash`.
3. **Chunked Pool Logs:** Fetch `eth_getLogs` across `[chunk_start..=chunk_end]` (e.g. `1,000`–`2,000` blocks per chunk, benchmarked in 0.8.0.2.2) split into `<= 10`-address chunks (`addrs.chunks(10)`). Decode via `decode_pool_log()`, sort by `(block_number, tx_index, log_index)`, and apply to `PoolStateStore::apply_block_logs()`.
4. **Fail-Closed Guarantees:** Never treat an `eth_getLogs` or header error as empty events; persist per-chunk checkpoints (`chunk_<start>_<end>.json` or SQLite/binary-framed store) with last validated `(block_number, block_hash)`.

---

## 5. Stage B — Candidate Quote Verification Design

1. **Local State Prefilter (Filter Only):** At each block `b`, using reconstructed `PoolStateStore` state, compute local candidate outputs across all 264 routes × 4 loan sizes (`1,056` combinations/block). Apply a conservative prefilter (e.g. `local_gross_out > loan_amount` or within `-5 bps` tolerance to account for rounding).
2. **Exact-Block RPC Verification:** Only for `(b, route, loan_size)` passing the prefilter (plus `>= 2` small `0.01 WETH` WETH->USDC reference quotes on execution blocks `b + 1` that have USDC-borrowed candidates):
   - Schedule independent Leg 1 `ExactBlockRpcQuoter` calls (deduplicated by `(chain_id, block_number, block_hash, pool, token_in, token_out, amount_in)`).
   - Schedule dependent Leg 2 `ExactBlockRpcQuoter` calls **only** when Leg 1 returned `l1_out > 0`; if Leg 1 failed, record `QuoteLegOutcome::SkippedDependency` for Leg 2.
   - Fetch `GasPriceOracle.getL1Fee` and `BalancerV2` `getFlashLoanFeePercentage()` at `b` and `b + 1` for candidate blocks.
3. **Strict Provenance:** Local prefilter outputs are NEVER stored as `ExactBlockRpcQuoter` or used for `VerifiedProfitable` verdicts.

---

## 6. RPC Concurrency, JSON-RPC Batching & Backpressure Design

- **Measured Provider Behavior (`https://base-rpc.publicnode.com`):**
  - **JSON-RPC Batching:** Verified supported (`2`-call batch `[eth_chainId, eth_blockNumber]` returned 2-element JSON array). Larger batch sizes (`20`, `50`, `100`) and `eth_getLogs` max block-span remain **unmeasured** and must be benchmarked in a small 0.8.0.2.2 smoke test before full collection.
  - **Multicall:** **Do NOT use EVM Multicall** for Uniswap V3 / Aerodrome CL `QuoterV2` calls because `Quoter` implementations rely on revert-based return data / gas-metering behavior that Multicall wrappers can alter. Use JSON-RPC HTTP batching of individual `eth_call`s instead.
  - **Deployment Identity Caching:** Within a single block/run, `verify_leg_pool_deployment_at_block` (`quoter.factory()` + `factory.getPool()`) is immutable factory state for a given pool; verifying it once at `baseline_block` (and/or once per chunk) rather than 3x per quote cuts RPC calls per quote from **3 to 1** (a 3x reduction before prefiltering).
- **Bounded Concurrency & Backpressure:**
  - Initial concurrency: `4–8` concurrent HTTP requests/batches.
  - Track `p50/p95/p99` latency, `RateLimited` (`429`, `-32005`, `-32016`), `ServerFailure` (`5xx`, `-32603`), `NetworkTimeoutOrConnection`, `MalformedResponse`, and `Unknown` counts.
  - Adaptive backpressure: halve concurrency (down to `1`) and increase inter-batch pacing on `RateLimited` or `p95 > 3s`.

---

## 7. Request-Volume & Storage Estimate (30-Day Window, ~1,296,000 Blocks)

| Workload Component | Requests Needed | Batching / Concurrency | Notes |
| --- | --- | --- | --- |
| Range resolution (binary search) | ~25 `eth_getBlockByNumber` | Sequential | Executed once at startup |
| Registry discovery & baseline state | ~45 `eth_call` | Sequential/Batched | Executed once at `from_block` |
| **Stage A:** Block headers (contiguous) | `1,296,000` `eth_getBlockByNumber` | ~`12,960` JSON-RPC batches (100/batch) | ~7–15 min at 4–8 concurrency (estimated; unmeasured at scale) |
| **Stage A:** Pool event logs (12 pools) | ~`1,296`–`2,592` `eth_getLogs` | 2 address-chunks/block-chunk (1,000–2,000 blocks/chunk) | PublicNode `<= 10` addresses/filter |
| **Stage B:** Local prefiltering | `0` RPC calls | Local CPU (`PoolStateStore`) | Evaluates 1,056 combinations/block (~1.37B local evals) |
| **Stage B:** Exact-block RPC verification | `K * (~3..5)` `eth_call`s per candidate block | Batched + deduplicated | `K` = number of blocks with prefilter-passing candidates (empirical `K` unknown until Stage A + prefilter run) |
| Retries & failed requests | Bounded (`<= max_retries` per item) | Exponential backoff | Tracked explicitly in manifest |

*Storage note:* Storing 1.3M blocks in uncompressed pretty JSON would be tens of GB; Phase 0.8.0.2.2 should store compact NDJSON / gzipped chunks or SQLite with `dataset_hash` computed over canonical serialized blocks.

---

## 8. Checkpoint, Coverage, and Manifest Specifications

- **Checkpoint Compatibility:** `CheckpointBaseline` binds `chain_id`, `from_block`, `from_block_hash`, `to_block`, `to_block_hash`, `checkpoint_schema_version`, `route_generation_version`, `quote_collection_policy_version`, `SourceRevision`, `RouteRegistryReport`, and `CollectionConfigSnapshot.config_fingerprint`. Resume verifies continuity (`parent_hash == prev.hash`) at chunk boundaries and rejects mismatches.
- **Coverage Counters (Preserved & Extended):**
  - Stage A: `expected_blocks`, `collected_blocks`, `missing_blocks`, `failed_header_requests`, `event_chunks_attempted`, `event_chunks_completed`, `event_chunks_failed`, `market_state_complete`.
  - Stage B: `local_evaluations`, `prefilter_passing_candidates`, `expected_quote_evaluations`, `attempted_quote_evaluations`, `successful_exact_block_rpc_quotes`, `successful_local_state_quotes`, `failed_quotes`, `missing_quotes`, `skipped_dependency_quotes`, `quote_attempt_success_rate`, `total_route_leg_completion_rate`, `quote_attempts_complete`, `all_route_legs_evaluated`.
- **Dataset Manifest:** Records `from_block/to_block`, timestamps, boundary hashes, `dataset_hash`, `SourceRevision` (`git_sha`, `git_dirty`), `config_fingerprint`, policy/schema versions, redacted provider URL, start/end UTC timestamps, RPC request/retry/error-class counts, and all coverage/completeness flags.

---

## 9. Failure-Mode & Recovery Analysis

1. **PublicNode `eth_getLogs` block-span or response-size limit:** Mitigate by adaptive chunk halving (e.g. `2000 -> 1000 -> 250` blocks) on RPC `-32005` / `-32602` / timeout errors, never treating a failed chunk as empty.
2. **CL `TickMap` window invalidation:** If a swap crosses outside `PoolStateStore`'s loaded bitmap word range during Stage A replay, `PoolStateStore` marks the pool `Incomplete` (fail-closed); Stage B must treat that pool as `UnavailablePoolState` (or re-anchor CL tick window at that block with recorded RPC provenance).
3. **JSON-RPC batch partial failure:** Parse each response element by `id`; retry only failed/missing IDs through `classify_rpc_error_details`.
4. **Mid-run crash or process kill:** Chunk-level atomic write (`write temp -> rename`) ensures resume restarts cleanly from the last complete chunk.

---

## 10. Staged Implementation Plan for Phase 0.8.0.2.2

1. **0.8.0.2.2a — Local Prefilter Quoter (`crates/shared`):** Implement and unit-test read-only `quote_aerodrome_v2_out` and `quote_cl_exact_input_single` against RPC `QuoterV2` on Base Mainnet blocks for parity validation (strictly for prefiltering).
2. **0.8.0.2.2b — Stage A/B Pipeline & Batching (`phase_0_8_research.rs`):** Implement dynamic 30-day range resolution, JSON-RPC batching, bounded concurrency + backpressure, deployment-verification caching, and Stage A/B separation.
3. **0.8.0.2.2c — Smoke Benchmark (e.g. 500 blocks):** Measure PublicNode batch limits, `eth_getLogs` chunk limits, p50/p95/p99 latency, and rate-limit behavior before launching the 30-day collection.

---

## 11. Acceptance Checklist

| Criterion | Evidence / Status |
| --- | --- |
| Validated route universe checked against repo | Verified in `phase_0_8_research.rs` (`12` pools, `264` routes, `4` sizes/dir) |
| 30-day dynamic range resolution specified | Specified in Section 3; PublicNode 30d archive verified (`74256061`) |
| Does not assume sequential per-block RPC quotes | Stage A/B separation + local prefilter + batching in Sections 5–6 |
| Market-state collection & quote verification separated | Explicitly separated in Section 5 |
| Exact-block RPC provenance retained | `ExactBlockRpcQuoter` required for all Stage B verified quotes |
| Provider limits & bounded concurrency respected | `<= 10` addr `getLogs`, `4–8` concurrency, adaptive backpressure |
| JSON-RPC batching verified | Probed on PublicNode (`2`-call batch succeeded); larger batches to be benchmarked |
| `SkippedDependency` semantics preserved | Preserved in Section 8 |
| Typed error classification & bounded retries intact | Preserved from Phase 0.8.0.1.3.1 |
| Checkpoint compatibility & continuity specified | `CollectionConfigSnapshot` + `parent_hash` continuity in Section 8 |
| Missing/failed/unattempted coverage distinguishable | Preserved in Section 8 |
| Credible request-volume estimate | Provided in Section 7 |
| No live tx, signing, broadcasting, or capital used | `DRY_RUN=true`, `RESEARCH_MODE=true`, ₹0 capital |

**Recommendation:** **Not yet ready to start the 30-day collection run directly** — proceed to **Phase 0.8.0.2.2** implementation (starting with the local CL/AeroV2 prefilter quoter and a 500-block PublicNode batching/throughput benchmark) before running the full 30-day collection.
