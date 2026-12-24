use alloy::eips::BlockId;
use alloy::primitives::{Address, Bytes, B256};
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::{bail, Context, Result};
use shared::config::redact_url_credentials;
use shared::opportunity_verifier::{
    quote_leg_at_block, verify_opportunity_with_evidence, OpportunityCandidate, VerificationPolicy,
    VerifiedSwapLeg,
};
use shared::pool_state::{
    fetch_pool_state_at_block, IAerodromeCLPoolState, IUniswapV3PoolState, PoolId, PoolProtocol,
    PoolStateStore,
};
use shared::tx_cost::{
    reconstruct_tx_cost_from_parts, CostSource, IGasPriceOracleCost, RawReceiptCostFields,
    BASE_GAS_PRICE_ORACLE_ADDRESS,
};
use std::str::FromStr;
use tracing::info;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-rpc.publicnode.com";
const WETH_BASE: &str = "0x4200000000000000000000000000000000000006";
const USDC_BASE: &str = "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913";
const UNI_V3_POOL_WETH_USDC: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const UNI_V3_QUOTER_V2: &str = "0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a";
const UNI_V3_FACTORY: &str = "0x33128a8fc17869897dce68ed026d694621f6fdfd";
const AERO_CL_POOL_WETH_USDC: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const AERO_CL_QUOTER: &str = "0x254cF9E1E6e233aa1AC962CB9B05b2cfeAaE15b0";
const AERO_CL_FACTORY: &str = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a";

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    rpc_url: String,
    block_number: Option<u64>,
    loan_wei: u128,
    estimated_gas_units: u128,
    priority_fee_wei: u128,
    json_output: bool,
}

fn parse_cli_args<I, S>(args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut block_number = None;
    let mut loan_wei = 100_000_000_000_000_000_u128; // 0.1 WETH
    let mut estimated_gas_units = 320_000_u128;
    let mut priority_fee_wei = 10_000_000_u128; // 0.01 gwei
    let mut json_output = false;

    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut i = 1;
    while i < items.len() {
        match items[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = items.get(i).context("--rpc-url requires a value")?.clone();
            }
            "--block" => {
                i += 1;
                block_number = Some(
                    items
                        .get(i)
                        .context("--block requires a block number")?
                        .parse::<u64>()
                        .context("Invalid --block")?,
                );
            }
            "--loan-wei" => {
                i += 1;
                loan_wei = items
                    .get(i)
                    .context("--loan-wei requires a value")?
                    .parse::<u128>()
                    .context("Invalid --loan-wei")?;
            }
            "--gas-units" => {
                i += 1;
                estimated_gas_units = items
                    .get(i)
                    .context("--gas-units requires a value")?
                    .parse::<u128>()
                    .context("Invalid --gas-units")?;
            }
            "--priority-fee-wei" => {
                i += 1;
                priority_fee_wei = items
                    .get(i)
                    .context("--priority-fee-wei requires a value")?
                    .parse::<u128>()
                    .context("Invalid --priority-fee-wei")?;
            }
            "--json" => {
                json_output = true;
            }
            other => bail!("Unknown argument '{other}'"),
        }
        i += 1;
    }

    Ok(CliArgs {
        rpc_url,
        block_number,
        loan_wei,
        estimated_gas_units,
        priority_fee_wei,
        json_output,
    })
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

    let target_block = match cli.block_number {
        Some(b) => b,
        None => provider.get_block_number().await?,
    };
    let block = provider
        .get_block_by_number(target_block.into(), false.into())
        .await?
        .with_context(|| format!("Block {target_block} not found"))?;
    let block_hash = block.header.hash;
    let base_fee = block.header.base_fee_per_gas.map(|b| b as u128);
    let block_id = BlockId::number(target_block);

    info!(
        rpc = %redact_url_credentials(&cli.rpc_url),
        block = target_block,
        loan_wei = cli.loan_wei,
        "Starting read-only Phase 0.7.3 independent opportunity verification"
    );

    let weth = Address::from_str(WETH_BASE)?;
    let usdc = Address::from_str(USDC_BASE)?;
    let v3_pool_addr = Address::from_str(UNI_V3_POOL_WETH_USDC)?;
    let aero_pool_addr = Address::from_str(AERO_CL_POOL_WETH_USDC)?;

    let v3_contract = IUniswapV3PoolState::new(v3_pool_addr, &provider);
    let v3_t0 = v3_contract.token0().block(block_id).call().await?._0;
    let v3_t1 = v3_contract.token1().block(block_id).call().await?._0;
    let v3_fee = v3_contract
        .fee()
        .block(block_id)
        .call()
        .await?
        ._0
        .to::<u32>();
    let v3_ts = v3_contract
        .tickSpacing()
        .block(block_id)
        .call()
        .await?
        ._0
        .as_i32();
    let v3_id = PoolId::new(
        BASE_CHAIN_ID,
        v3_pool_addr,
        PoolProtocol::UniswapV3,
        v3_t0,
        v3_t1,
        None,
        Some(v3_fee),
        None,
        Some(v3_ts),
    )?;

    let aero_contract = IAerodromeCLPoolState::new(aero_pool_addr, &provider);
    let aero_t0 = aero_contract.token0().block(block_id).call().await?._0;
    let aero_t1 = aero_contract.token1().block(block_id).call().await?._0;
    let aero_ts = aero_contract
        .tickSpacing()
        .block(block_id)
        .call()
        .await?
        ._0
        .as_i32();
    let aero_id = PoolId::new(
        BASE_CHAIN_ID,
        aero_pool_addr,
        PoolProtocol::AerodromeCL,
        aero_t0,
        aero_t1,
        None,
        None,
        None,
        Some(aero_ts),
    )?;

    let mut store = PoolStateStore::new(BASE_CHAIN_ID);
    let v3_state = fetch_pool_state_at_block(&provider, &v3_id, block_id).await?;
    let aero_state = fetch_pool_state_at_block(&provider, &aero_id, block_id).await?;
    store.initialize_pool(v3_id, v3_state, target_block, block_hash)?;
    store.initialize_pool(aero_id, aero_state, target_block, block_hash)?;

    let candidate = OpportunityCandidate {
        chain_id: BASE_CHAIN_ID,
        block_number: target_block,
        symbol: "WETH/USDC".to_string(),
        borrow_token: weth,
        intermediate_token: usdc,
        loan_amount_wei: cli.loan_wei,
        leg1: VerifiedSwapLeg {
            pool: v3_pool_addr,
            protocol: PoolProtocol::UniswapV3,
            router_or_quoter: Address::from_str(UNI_V3_QUOTER_V2)?,
            factory: Address::from_str(UNI_V3_FACTORY)?,
            fee_or_tick_spacing: v3_fee as i32,
            stable: false,
        },
        leg2: VerifiedSwapLeg {
            pool: aero_pool_addr,
            protocol: PoolProtocol::AerodromeCL,
            router_or_quoter: Address::from_str(AERO_CL_QUOTER)?,
            factory: Address::from_str(AERO_CL_FACTORY)?,
            fee_or_tick_spacing: aero_ts,
            stable: false,
        },
        flash_loan_fee_bps: 0,
        quoted_leg1_out_wei: None,
        quoted_leg2_out_wei: None,
    };

    let leg1_out = quote_leg_at_block(
        &provider,
        &candidate.leg1,
        weth,
        usdc,
        cli.loan_wei,
        block_id,
    )
    .await?;
    let leg2_out =
        quote_leg_at_block(&provider, &candidate.leg2, usdc, weth, leg1_out, block_id).await?;

    // Estimate L1 fee for a representative 452-byte executeArbitrageMulti calldata at target_block
    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?;
    let oracle = IGasPriceOracleCost::new(oracle_addr, &provider);
    let sample_calldata = Bytes::from(vec![0xaa_u8; 452]);
    let l1_est = u128::try_from(
        oracle
            .getL1Fee(sample_calldata)
            .block(block_id)
            .call()
            .await?
            ._0,
    )
    .context("L1 estimate overflows u128")?;

    let eff_gas_price = base_fee.map(|bf| bf.saturating_add(cli.priority_fee_wei));
    let pre_exec_receipt = RawReceiptCostFields {
        block_number: Some(target_block),
        tx_index: None,
        status: None,
        gas_used: Some(cli.estimated_gas_units),
        effective_gas_price_wei: eff_gas_price,
        l1_fee_wei: None,
        l1_gas_used: None,
        l1_gas_price_wei: None,
        l1_fee_scalar: None,
    };
    let cost = reconstruct_tx_cost_from_parts(
        BASE_CHAIN_ID,
        B256::ZERO,
        &pre_exec_receipt,
        base_fee,
        Some((l1_est, CostSource::EstimatedGasPriceOracleCalldataOnly)),
        None,
    );

    let policy = VerificationPolicy {
        max_signal_age_blocks: 2,
        min_net_profit_wei: 1,
        allow_estimate_assisted_costs: true,
        min_priority_fee_per_gas_wei: None,
    };

    let report = verify_opportunity_with_evidence(
        &candidate,
        target_block,
        &store,
        leg1_out,
        leg2_out,
        &cost,
        &policy,
    );

    let warning = "HYPOTHETICAL SCENARIO ONLY — uses assumed gas units, assumed priority fee, and synthetic 452-byte 0xaa calldata for L1 oracle estimate; NOT independently verified executable profitability";
    let cli_report = serde_json::json!({
        "warning": warning,
        "scenario_assumptions": {
            "assumed_gas_units": cli.estimated_gas_units,
            "assumed_priority_fee_wei": cli.priority_fee_wei,
            "synthetic_l1_calldata_bytes": 452,
            "synthetic_l1_calldata_note": "Calldata-only synthetic 0xaa probe passed to GasPriceOracle.getL1Fee; excludes RLP tx envelope and actual execution calldata"
        },
        "report": report,
    });

    if cli.json_output {
        println!("{}", serde_json::to_string_pretty(&cli_report)?);
    } else {
        info!(
            warning,
            block = target_block,
            leg1_out,
            leg2_out,
            assumed_gas_units = cli.estimated_gas_units,
            assumed_priority_fee_wei = cli.priority_fee_wei,
            cost_is_actual_only = report.cost_is_actual_only,
            cost_completeness = ?report.cost_completeness,
            verdict = ?report.verdict,
            total_cost_wei = ?report.total_cost_wei,
            post_tax_net_wei = ?report.post_tax_net_wei,
            "Hypothetical scenario opportunity check finished (NOT actual execution cost)"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args_opportunity_verify() {
        let cli = parse_cli_args([
            "opportunity_verify",
            "--rpc-url",
            "https://example.invalid",
            "--block",
            "74530000",
            "--loan-wei",
            "50000000000000000",
            "--json",
        ])
        .unwrap();
        assert_eq!(cli.block_number, Some(74530000));
        assert_eq!(cli.loan_wei, 50_000_000_000_000_000);
        assert!(cli.json_output);
    }
}
