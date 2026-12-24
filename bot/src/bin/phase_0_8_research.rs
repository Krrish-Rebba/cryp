use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::Filter;
use alloy::sol;
use anyhow::{bail, Context, Result};
use shared::config::redact_url_credentials;
use shared::historical_replay::{
    quote_v2_constant_product_out, replay_historical_dataset, summarize_replay_report,
    BlockFinancingEvidence, FinancingFeeEvidence, HistoricalReplayDataset, InitialPoolSnapshot,
    QuoteProvenanceSource, RecordedBlockData, RecordedPairQuote, ReplayCostAssumptions,
    ReplayRouteSpec,
};
use shared::opportunity_verifier::{quote_leg_at_block, VerificationPolicy, VerifiedSwapLeg};
use shared::pool_state::{
    decode_pool_log, fetch_pool_state_at_block, IAerodromeCLPoolState, IUniswapV2PairState,
    IUniswapV3PoolState, PoolId, PoolLogEvent, PoolProtocol, PoolStateStore,
};
use shared::tx_cost::{CostSource, IGasPriceOracleCost, BASE_GAS_PRICE_ORACLE_ADDRESS};
use std::collections::HashMap;
use std::str::FromStr;
use tracing::info;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-rpc.publicnode.com";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const WETH_BASE: &str = "0x4200000000000000000000000000000000000006";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";

const UNI_V2_POOL_WETH_USDC: &str = "0x88a43bbdf9d098eec7bceda4e2494615dfd9bb9c";
const UNI_V2_ROUTER: &str = "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24";
const UNI_V2_FACTORY: &str = "0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6";

const UNI_V3_POOL_WETH_USDC: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const UNI_V3_QUOTER_V2: &str = "0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a";
const UNI_V3_FACTORY: &str = "0x33128a8fc17869897dce68ed026d694621f6fdfd";

const AERO_CL_POOL_WETH_USDC: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const AERO_CL_QUOTER: &str = "0x254cF9E1E6e233aa1AC962CB9B05b2cfeAaE15b0";
const AERO_CL_FACTORY: &str = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a";

sol! {
    #[sol(rpc)]
    interface IBalancerVaultResearch {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorResearch {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    rpc_url: String,
    blocks: u64,
    pace_ms: u64,
    dataset_out: Option<String>,
    summary_out: Option<String>,
}

fn parse_cli_args<I, S>(args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut blocks = 10_u64;
    let mut pace_ms = 200_u64;
    let mut dataset_out = None;
    let mut summary_out = None;

    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut i = 1;
    while i < items.len() {
        match items[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = items.get(i).context("--rpc-url requires a value")?.clone();
            }
            "--blocks" => {
                i += 1;
                blocks = items.get(i).context("--blocks requires a value")?.parse()?;
            }
            "--pace-ms" => {
                i += 1;
                pace_ms = items
                    .get(i)
                    .context("--pace-ms requires a value")?
                    .parse()?;
            }
            "--dataset-out" => {
                i += 1;
                dataset_out = Some(
                    items
                        .get(i)
                        .context("--dataset-out requires a path")?
                        .clone(),
                );
            }
            "--summary-out" => {
                i += 1;
                summary_out = Some(
                    items
                        .get(i)
                        .context("--summary-out requires a path")?
                        .clone(),
                );
            }
            other => bail!("Unknown argument '{other}'"),
        }
        i += 1;
    }

    Ok(CliArgs {
        rpc_url,
        blocks: blocks.max(2),
        pace_ms,
        dataset_out,
        summary_out,
    })
}

fn research_routes() -> Result<Vec<ReplayRouteSpec>> {
    let weth = Address::from_str(WETH_BASE)?;
    let usdc = Address::from_str(USDC_BASE)?;

    let v2 = VerifiedSwapLeg {
        pool: Address::from_str(UNI_V2_POOL_WETH_USDC)?,
        protocol: PoolProtocol::UniswapV2,
        router_or_quoter: Address::from_str(UNI_V2_ROUTER)?,
        factory: Address::from_str(UNI_V2_FACTORY)?,
        fee_or_tick_spacing: 0,
        stable: false,
    };
    let v3 = VerifiedSwapLeg {
        pool: Address::from_str(UNI_V3_POOL_WETH_USDC)?,
        protocol: PoolProtocol::UniswapV3,
        router_or_quoter: Address::from_str(UNI_V3_QUOTER_V2)?,
        factory: Address::from_str(UNI_V3_FACTORY)?,
        fee_or_tick_spacing: 500,
        stable: false,
    };
    let aero_cl = VerifiedSwapLeg {
        pool: Address::from_str(AERO_CL_POOL_WETH_USDC)?,
        protocol: PoolProtocol::AerodromeCL,
        router_or_quoter: Address::from_str(AERO_CL_QUOTER)?,
        factory: Address::from_str(AERO_CL_FACTORY)?,
        fee_or_tick_spacing: 100,
        stable: false,
    };

    let legs = [("V2", v2), ("V3(500)", v3), ("AeroCL(100)", aero_cl)];
    let mut routes = Vec::new();
    for (n1, l1) in &legs {
        for (n2, l2) in &legs {
            if n1 == n2 {
                continue;
            }
            routes.push(ReplayRouteSpec {
                symbol: format!("WETH/USDC ({n1}->{n2})"),
                lender: "BalancerV2".to_string(),
                borrow_token: weth,
                intermediate_token: usdc,
                leg1: l1.clone(),
                leg2: l2.clone(),
            });
        }
    }
    Ok(routes)
}

async fn resolve_balancer_financing<P, T>(
    provider: &P,
    block_number: u64,
    block_hash: B256,
) -> BlockFinancingEvidence
where
    P: Provider<T>,
    T: alloy::transports::Transport + Clone,
{
    let bid = BlockId::number(block_number);
    let vault_addr = Address::from_str(BALANCER_V2_VAULT).expect("valid vault");
    let vault = IBalancerVaultResearch::new(vault_addr, provider);
    let collector_addr = match vault.getProtocolFeesCollector().block(bid).call().await {
        Ok(r) => r._0,
        Err(e) => {
            return BlockFinancingEvidence {
                lender: "BalancerV2".to_string(),
                block_number,
                block_hash,
                source_contract: vault_addr,
                fee_evidence: FinancingFeeEvidence::Unknown {
                    reason: format!("getProtocolFeesCollector failed: {e}"),
                },
            };
        }
    };
    let collector = IProtocolFeesCollectorResearch::new(collector_addr, provider);
    match collector
        .getFlashLoanFeePercentage()
        .block(bid)
        .call()
        .await
    {
        Ok(r) => {
            let unit = U256::from(100_000_000_000_000_u128);
            let bps_u256 = (r._0 + unit - U256::from(1)) / unit;
            let fee_bps = u128::try_from(bps_u256).unwrap_or(u128::MAX);
            BlockFinancingEvidence {
                lender: "BalancerV2".to_string(),
                block_number,
                block_hash,
                source_contract: collector_addr,
                fee_evidence: FinancingFeeEvidence::VerifiedOnChain {
                    fee_bps,
                    source: "BalancerV2 ProtocolFeesCollector.getFlashLoanFeePercentage()"
                        .to_string(),
                },
            }
        }
        Err(e) => BlockFinancingEvidence {
            lender: "BalancerV2".to_string(),
            block_number,
            block_hash,
            source_contract: collector_addr,
            fee_evidence: FinancingFeeEvidence::Unknown {
                reason: format!("getFlashLoanFeePercentage failed: {e}"),
            },
        },
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = parse_cli_args(std::env::args())?;
    let url = cli.rpc_url.parse().context("Invalid --rpc-url")?;
    let provider = ProviderBuilder::new().on_http(url);
    let chain_id = provider.get_chain_id().await?;
    if chain_id != BASE_CHAIN_ID {
        bail!("Expected Base Mainnet chain_id {BASE_CHAIN_ID}, got {chain_id}");
    }

    let to_block = provider.get_block_number().await?;
    let from_block = to_block.saturating_sub(cli.blocks);
    let routes = research_routes()?;
    let loan_sizes_wei = vec![
        10_000_000_000_000_000_u128,  // 0.01 WETH
        50_000_000_000_000_000_u128,  // 0.05 WETH
        100_000_000_000_000_000_u128, // 0.10 WETH
        500_000_000_000_000_000_u128, // 0.50 WETH
    ];

    info!(
        rpc = %redact_url_credentials(&cli.rpc_url),
        from_block,
        to_block,
        routes = routes.len(),
        loan_sizes = loan_sizes_wei.len(),
        "Starting read-only Phase 0.8.0 multi-route multi-size arbitrage research"
    );

    let base_blk = provider
        .get_block_by_number(from_block.into(), false.into())
        .await?
        .with_context(|| format!("Baseline block {from_block} not found"))?;
    let base_bid = BlockId::number(from_block);

    let v2_addr = Address::from_str(UNI_V2_POOL_WETH_USDC)?;
    let v3_addr = Address::from_str(UNI_V3_POOL_WETH_USDC)?;
    let aero_addr = Address::from_str(AERO_CL_POOL_WETH_USDC)?;

    let v2_c = IUniswapV2PairState::new(v2_addr, &provider);
    let v2_id = PoolId::new(
        BASE_CHAIN_ID,
        v2_addr,
        PoolProtocol::UniswapV2,
        v2_c.token0().block(base_bid).call().await?._0,
        v2_c.token1().block(base_bid).call().await?._0,
        Some(30),
        None,
        None,
        None,
    )?;

    let v3_c = IUniswapV3PoolState::new(v3_addr, &provider);
    let v3_id = PoolId::new(
        BASE_CHAIN_ID,
        v3_addr,
        PoolProtocol::UniswapV3,
        v3_c.token0().block(base_bid).call().await?._0,
        v3_c.token1().block(base_bid).call().await?._0,
        None,
        Some(v3_c.fee().block(base_bid).call().await?._0.to::<u32>()),
        None,
        Some(v3_c.tickSpacing().block(base_bid).call().await?._0.as_i32()),
    )?;

    let aero_c = IAerodromeCLPoolState::new(aero_addr, &provider);
    let aero_id = PoolId::new(
        BASE_CHAIN_ID,
        aero_addr,
        PoolProtocol::AerodromeCL,
        aero_c.token0().block(base_bid).call().await?._0,
        aero_c.token1().block(base_bid).call().await?._0,
        None,
        None,
        None,
        Some(
            aero_c
                .tickSpacing()
                .block(base_bid)
                .call()
                .await?
                ._0
                .as_i32(),
        ),
    )?;

    let initial_pools = vec![
        InitialPoolSnapshot {
            id: v2_id.clone(),
            state: fetch_pool_state_at_block(&provider, &v2_id, base_bid).await?,
        },
        InitialPoolSnapshot {
            id: v3_id.clone(),
            state: fetch_pool_state_at_block(&provider, &v3_id, base_bid).await?,
        },
        InitialPoolSnapshot {
            id: aero_id.clone(),
            state: fetch_pool_state_at_block(&provider, &aero_id, base_bid).await?,
        },
    ];

    let mut local_store = PoolStateStore::new(BASE_CHAIN_ID);
    for init in &initial_pools {
        local_store.initialize_pool(
            init.id.clone(),
            init.state.clone(),
            from_block,
            base_blk.header.hash,
        )?;
    }

    let mut proto_map = HashMap::new();
    proto_map.insert(v2_addr, PoolProtocol::UniswapV2);
    proto_map.insert(v3_addr, PoolProtocol::UniswapV3);
    proto_map.insert(aero_addr, PoolProtocol::AerodromeCL);
    let addrs = vec![v2_addr, v3_addr, aero_addr];
    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?;
    let oracle = IGasPriceOracleCost::new(oracle_addr, &provider);
    let sample_calldata = Bytes::from(vec![0xaa_u8; 452]);

    let mut blocks = Vec::new();
    for b in (from_block + 1)..=to_block {
        if cli.pace_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(cli.pace_ms)).await;
        }
        let blk = provider
            .get_block_by_number(b.into(), false.into())
            .await?
            .with_context(|| format!("Block {b} not found"))?;
        let bid = BlockId::number(b);

        let filter = Filter::new()
            .address(addrs.clone())
            .from_block(b)
            .to_block(b);
        let raw_logs = provider.get_logs(&filter).await?;
        let mut events: Vec<PoolLogEvent> = Vec::new();
        for log in &raw_logs {
            if let Some(&proto) = proto_map.get(&log.address()) {
                if let Some(ev) = decode_pool_log(log, proto)? {
                    events.push(ev);
                }
            }
        }
        local_store.apply_block_logs(b, blk.header.hash, blk.header.parent_hash, events.clone())?;

        let l1_est = u128::try_from(
            oracle
                .getL1Fee(sample_calldata.clone())
                .block(bid)
                .call()
                .await?
                ._0,
        )?;
        let financing = resolve_balancer_financing(&provider, b, blk.header.hash).await;

        let mut recorded_quotes = Vec::new();
        let mut seen_quote_keys = std::collections::HashSet::new();
        for route in &routes {
            for &loan_wei in &loan_sizes_wei {
                let l1_out = if route.leg1.protocol == PoolProtocol::UniswapV2 {
                    let rec = local_store
                        .usable_pool_state(&route.leg1.pool, b)
                        .map_err(|r| anyhow::anyhow!("V2 unavailable at {b}: {r:?}"))?;
                    quote_v2_constant_product_out(
                        &rec.id,
                        rec.state.as_ref().unwrap(),
                        route.borrow_token,
                        route.intermediate_token,
                        loan_wei,
                    )?
                } else {
                    let out = quote_leg_at_block(
                        &provider,
                        &route.leg1,
                        route.borrow_token,
                        route.intermediate_token,
                        loan_wei,
                        bid,
                    )
                    .await?;
                    if seen_quote_keys.insert((route.leg1.pool, route.borrow_token, loan_wei)) {
                        recorded_quotes.push(RecordedPairQuote {
                            chain_id: BASE_CHAIN_ID,
                            block_number: b,
                            block_hash: blk.header.hash,
                            pool: route.leg1.pool,
                            protocol: route.leg1.protocol,
                            token_in: route.borrow_token,
                            token_out: route.intermediate_token,
                            amount_in_wei: loan_wei,
                            amount_out_wei: out,
                            source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                        });
                    }
                    out
                };

                if route.leg2.protocol != PoolProtocol::UniswapV2
                    && seen_quote_keys.insert((route.leg2.pool, route.intermediate_token, l1_out))
                {
                    let l2_out = quote_leg_at_block(
                        &provider,
                        &route.leg2,
                        route.intermediate_token,
                        route.borrow_token,
                        l1_out,
                        bid,
                    )
                    .await?;
                    recorded_quotes.push(RecordedPairQuote {
                        chain_id: BASE_CHAIN_ID,
                        block_number: b,
                        block_hash: blk.header.hash,
                        pool: route.leg2.pool,
                        protocol: route.leg2.protocol,
                        token_in: route.intermediate_token,
                        token_out: route.borrow_token,
                        amount_in_wei: l1_out,
                        amount_out_wei: l2_out,
                        source: QuoteProvenanceSource::ExactBlockRpcQuoter,
                    });
                }
            }
        }

        blocks.push(RecordedBlockData {
            block_number: b,
            block_hash: blk.header.hash,
            parent_hash: blk.header.parent_hash,
            base_fee_per_gas_wei: blk.header.base_fee_per_gas.map(|x| x as u128),
            estimated_l1_fee_wei: Some(l1_est),
            estimated_l1_fee_source: Some(CostSource::EstimatedGasPriceOracleCalldataOnly),
            financing,
            events,
            recorded_quotes,
        });
    }

    let dataset = HistoricalReplayDataset {
        chain_id: BASE_CHAIN_ID,
        baseline_block: from_block,
        baseline_block_hash: base_blk.header.hash,
        initial_pools,
        blocks,
    };

    if let Some(ds_path) = &cli.dataset_out {
        std::fs::write(ds_path, serde_json::to_string_pretty(&dataset)?)?;
    }

    let policy = VerificationPolicy {
        max_signal_age_blocks: 2,
        min_net_profit_wei: 1,
        allow_estimate_assisted_costs: true,
        min_priority_fee_per_gas_wei: None,
    };
    let cost_assumptions = ReplayCostAssumptions {
        assumed_gas_units: 320_000,
        assumed_priority_fee_wei: 10_000_000,
        l1_calldata_scenario_note:
            "Synthetic 452-byte 0xaa calldata L1 oracle estimate; excludes RLP envelope and actual execution calldata"
                .to_string(),
    };

    let report = replay_historical_dataset(
        &dataset,
        &routes,
        &loan_sizes_wei,
        &policy,
        &cost_assumptions,
    )?;
    let summary = summarize_replay_report(&dataset, &routes, &report)?;
    let summary_json = serde_json::to_string_pretty(&summary)?;
    if let Some(s_path) = &cli.summary_out {
        std::fs::write(s_path, &summary_json)?;
    }
    println!("{summary_json}");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args_and_research_routes() {
        let cli =
            parse_cli_args(["phase_0_8_research", "--blocks", "15", "--pace-ms", "200"]).unwrap();
        assert_eq!(cli.blocks, 15);
        assert_eq!(cli.pace_ms, 200);
        let routes = research_routes().unwrap();
        assert_eq!(routes.len(), 6);
    }
}
