use alloy::eips::BlockId;
use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::Filter;
use anyhow::{bail, Context, Result};
use shared::config::redact_url_credentials;
use shared::pool_state::{
    decode_pool_log, fetch_pool_state_at_block, IAerodromeCLPoolState, IAerodromeV2PoolState,
    IUniswapV2PairState, IUniswapV3PoolState, PoolId, PoolLogEvent, PoolProtocol, PoolStateStore,
};
use std::collections::HashMap;
use std::str::FromStr;
use tracing::{error, info, warn};

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://mainnet.base.org";

#[derive(Debug, Clone, PartialEq, Eq)]
struct PoolArg {
    protocol: PoolProtocol,
    address: Address,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    rpc_url: String,
    from_block: Option<u64>,
    to_block: Option<u64>,
    blocks: u64,
    checkpoint_every: u64,
    pace_ms: u64,
    pools: Vec<PoolArg>,
}

fn parse_pool_arg(raw: &str) -> Result<PoolArg> {
    let (proto_str, addr_str) = raw
        .split_once(':')
        .with_context(|| format!("Expected <protocol>:<address>, got '{raw}'"))?;
    let protocol = match proto_str.trim().to_ascii_lowercase().as_str() {
        "v2" | "uniswapv2" | "uniswap_v2" => PoolProtocol::UniswapV2,
        "v3" | "uniswapv3" | "uniswap_v3" => PoolProtocol::UniswapV3,
        "aerov2" | "aerodrome_v2" | "aerodromev2" => PoolProtocol::AerodromeV2,
        "aerocl" | "aerodrome_cl" | "slipstream" => PoolProtocol::AerodromeCL,
        other => bail!("Unknown pool protocol '{other}'"),
    };
    let address = Address::from_str(addr_str.trim())
        .with_context(|| format!("Invalid pool address '{addr_str}'"))?;
    if address == Address::ZERO {
        bail!("Pool address cannot be zero");
    }
    Ok(PoolArg { protocol, address })
}

fn parse_cli_args<I, S>(args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut from_block = None;
    let mut to_block = None;
    let mut blocks = 5_u64;
    let mut checkpoint_every = 5_u64;
    let mut pace_ms = 250_u64;
    let mut pools = Vec::new();

    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut i = 1;
    while i < items.len() {
        match items[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = items.get(i).context("--rpc-url requires a value")?.clone();
            }
            "--from-block" => {
                i += 1;
                from_block = Some(
                    items
                        .get(i)
                        .context("--from-block requires a value")?
                        .parse::<u64>()
                        .context("Invalid --from-block")?,
                );
            }
            "--to-block" => {
                i += 1;
                to_block = Some(
                    items
                        .get(i)
                        .context("--to-block requires a value")?
                        .parse::<u64>()
                        .context("Invalid --to-block")?,
                );
            }
            "--blocks" => {
                i += 1;
                blocks = items
                    .get(i)
                    .context("--blocks requires a value")?
                    .parse::<u64>()
                    .context("Invalid --blocks")?;
            }
            "--checkpoint-every" => {
                i += 1;
                checkpoint_every = items
                    .get(i)
                    .context("--checkpoint-every requires a value")?
                    .parse::<u64>()
                    .context("Invalid --checkpoint-every")?;
            }
            "--pace-ms" => {
                i += 1;
                pace_ms = items
                    .get(i)
                    .context("--pace-ms requires a value")?
                    .parse::<u64>()
                    .context("Invalid --pace-ms")?;
            }
            "--pool" => {
                i += 1;
                let spec = items
                    .get(i)
                    .context("--pool requires <protocol>:<address>")?;
                pools.push(parse_pool_arg(spec)?);
            }
            other => bail!("Unknown argument '{other}'"),
        }
        i += 1;
    }

    if pools.is_empty() {
        // Default Base mainnet WETH/USDC pools across all four supported protocols
        pools.push(parse_pool_arg(
            "v2:0x88a43bbdf9d098eec7bceda4e2494615dfd9bb9c",
        )?);
        pools.push(parse_pool_arg(
            "aerov2:0xcdac0d6c6c59727a65f871236188350531885c43",
        )?);
        pools.push(parse_pool_arg(
            "v3:0xd0b53d9277642d899df5c87a3966a349a798f224",
        )?);
        pools.push(parse_pool_arg(
            "aerocl:0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59",
        )?);
    }

    Ok(CliArgs {
        rpc_url,
        from_block,
        to_block,
        blocks: blocks.max(1),
        checkpoint_every: checkpoint_every.max(1),
        pace_ms,
        pools,
    })
}

async fn resolve_pool_id<P, T>(provider: &P, arg: &PoolArg, block_id: BlockId) -> Result<PoolId>
where
    P: Provider<T>,
    T: alloy::transports::Transport + Clone,
{
    match arg.protocol {
        PoolProtocol::UniswapV2 => {
            let c = IUniswapV2PairState::new(arg.address, provider);
            let t0 = c.token0().block(block_id).call().await?._0;
            let t1 = c.token1().block(block_id).call().await?._0;
            PoolId::new(
                BASE_CHAIN_ID,
                arg.address,
                arg.protocol,
                t0,
                t1,
                Some(30),
                None,
                None,
                None,
            )
        }
        PoolProtocol::AerodromeV2 => {
            let c = IAerodromeV2PoolState::new(arg.address, provider);
            let t0 = c.token0().block(block_id).call().await?._0;
            let t1 = c.token1().block(block_id).call().await?._0;
            let stable = c.stable().block(block_id).call().await?._0;
            PoolId::new(
                BASE_CHAIN_ID,
                arg.address,
                arg.protocol,
                t0,
                t1,
                None,
                None,
                Some(stable),
                None,
            )
        }
        PoolProtocol::UniswapV3 => {
            let c = IUniswapV3PoolState::new(arg.address, provider);
            let t0 = c.token0().block(block_id).call().await?._0;
            let t1 = c.token1().block(block_id).call().await?._0;
            let fee = c.fee().block(block_id).call().await?._0.to::<u32>();
            let ts = c.tickSpacing().block(block_id).call().await?._0.as_i32();
            PoolId::new(
                BASE_CHAIN_ID,
                arg.address,
                arg.protocol,
                t0,
                t1,
                None,
                Some(fee),
                None,
                Some(ts),
            )
        }
        PoolProtocol::AerodromeCL => {
            let c = IAerodromeCLPoolState::new(arg.address, provider);
            let t0 = c.token0().block(block_id).call().await?._0;
            let t1 = c.token1().block(block_id).call().await?._0;
            let ts = c.tickSpacing().block(block_id).call().await?._0.as_i32();
            PoolId::new(
                BASE_CHAIN_ID,
                arg.address,
                arg.protocol,
                t0,
                t1,
                None,
                None,
                None,
                Some(ts),
            )
        }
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

    let chain_id = provider
        .get_chain_id()
        .await
        .context("Failed to fetch chain_id")?;
    if chain_id != BASE_CHAIN_ID {
        bail!("Expected Base Mainnet chain_id {BASE_CHAIN_ID}, got {chain_id}");
    }

    let latest = provider
        .get_block_number()
        .await
        .context("Failed to fetch latest block")?;
    let to_block = cli.to_block.unwrap_or(latest);
    let from_block = cli
        .from_block
        .unwrap_or_else(|| to_block.saturating_sub(cli.blocks));
    if from_block >= to_block {
        bail!("from_block ({from_block}) must be strictly less than to_block ({to_block})");
    }

    info!(
        rpc = %redact_url_credentials(&cli.rpc_url),
        from_block,
        to_block,
        pool_count = cli.pools.len(),
        "Starting read-only Phase 0.7.1 pool-state validation"
    );

    let start_block = provider
        .get_block_by_number(from_block.into(), false.into())
        .await?
        .with_context(|| format!("Start block {from_block} not found"))?;
    let start_hash = start_block.header.hash;

    let mut store = PoolStateStore::new(BASE_CHAIN_ID);
    let mut proto_by_addr: HashMap<Address, PoolProtocol> = HashMap::new();
    for p in &cli.pools {
        let id = resolve_pool_id(&provider, p, BlockId::number(from_block)).await?;
        let state = fetch_pool_state_at_block(&provider, &id, BlockId::number(from_block)).await?;
        let tick_info = state.tick_completeness().map(|tc| format!("{tc:?}"));
        store.initialize_pool(id, state, from_block, start_hash)?;
        proto_by_addr.insert(p.address, p.protocol);
        info!(pool = ?p.address, protocol = ?p.protocol, block = from_block, ?tick_info, "Initialized pool snapshot");
    }

    let addresses: Vec<Address> = cli.pools.iter().map(|p| p.address).collect();
    let mut total_mismatches = 0usize;

    for b in (from_block + 1)..=to_block {
        if cli.pace_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(cli.pace_ms)).await;
        }
        let blk = provider
            .get_block_by_number(b.into(), false.into())
            .await?
            .with_context(|| format!("Block {b} not found"))?;
        let block_hash = blk.header.hash;
        let parent_hash = blk.header.parent_hash;

        let filter = Filter::new()
            .address(addresses.clone())
            .from_block(b)
            .to_block(b);
        let raw_logs = provider.get_logs(&filter).await?;
        let mut events: Vec<PoolLogEvent> = Vec::new();
        for log in &raw_logs {
            let Some(&proto) = proto_by_addr.get(&log.address()) else {
                continue;
            };
            if let Some(ev) = decode_pool_log(log, proto)? {
                events.push(ev);
            }
        }

        let outcome = store.apply_block_logs(b, block_hash, parent_hash, events)?;
        info!(block = b, ?outcome, "Applied block logs");

        let is_checkpoint = (b - from_block) % cli.checkpoint_every == 0 || b == to_block;
        if is_checkpoint {
            for &addr in &addresses {
                let res = store.validate_pool_against_rpc(&provider, addr, b).await?;
                if res.matched {
                    info!(pool = ?addr, block = b, "RPC boundary validation PASSED");
                } else {
                    total_mismatches += 1;
                    error!(pool = ?addr, block = b, detail = %res.detail, "RPC boundary validation FAILED");
                }
            }
        }
    }

    if total_mismatches > 0 {
        warn!(
            total_mismatches,
            "Pool-state validation completed with mismatches"
        );
        bail!("Pool-state validation failed with {total_mismatches} mismatches");
    }

    info!("All pool-state RPC boundary validations PASSED");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pool_arg_and_cli_args() {
        let cli = parse_cli_args([
            "pool_state_validate",
            "--rpc-url",
            "https://example.invalid/v2/secret",
            "--from-block",
            "100",
            "--to-block",
            "110",
            "--checkpoint-every",
            "2",
            "--pool",
            "v2:0x1111111111111111111111111111111111111111",
            "--pool",
            "aerov2:0x2222222222222222222222222222222222222222",
        ])
        .unwrap();
        assert_eq!(cli.from_block, Some(100));
        assert_eq!(cli.to_block, Some(110));
        assert_eq!(cli.checkpoint_every, 2);
        assert_eq!(cli.pools.len(), 2);
        assert_eq!(cli.pools[0].protocol, PoolProtocol::UniswapV2);
        assert_eq!(cli.pools[1].protocol, PoolProtocol::AerodromeV2);
        assert!(parse_pool_arg("bad:0x1111111111111111111111111111111111111111").is_err());
    }
}
