use alloy::primitives::{Address, B256};
use alloy::providers::{Provider, ProviderBuilder};
use anyhow::{bail, Context, Result};
use shared::config::redact_url_credentials;
use shared::tx_cost::{reconstruct_tx_cost_from_rpc, BASE_GAS_PRICE_ORACLE_ADDRESS};
use std::str::FromStr;
use tracing::info;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-rpc.publicnode.com";

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    rpc_url: String,
    tx_hashes: Vec<B256>,
    sample_latest: usize,
    gross_profit_wei: Option<i128>,
    json_output: bool,
}

fn parse_cli_args<I, S>(args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut rpc_url = std::env::var("RPC_URL").unwrap_or_else(|_| DEFAULT_RPC_URL.to_string());
    let mut tx_hashes = Vec::new();
    let mut sample_latest = 3_usize;
    let mut gross_profit_wei = None;
    let mut json_output = false;

    let items: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut i = 1;
    while i < items.len() {
        match items[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = items.get(i).context("--rpc-url requires a value")?.clone();
            }
            "--tx" => {
                i += 1;
                let h = items.get(i).context("--tx requires a tx hash")?;
                tx_hashes
                    .push(B256::from_str(h).with_context(|| format!("Invalid tx hash '{h}'"))?);
            }
            "--sample-latest" => {
                i += 1;
                sample_latest = items
                    .get(i)
                    .context("--sample-latest requires a count")?
                    .parse::<usize>()
                    .context("Invalid --sample-latest")?;
            }
            "--gross-wei" => {
                i += 1;
                gross_profit_wei = Some(
                    items
                        .get(i)
                        .context("--gross-wei requires an i128 value")?
                        .parse::<i128>()
                        .context("Invalid --gross-wei")?,
                );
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
        tx_hashes,
        sample_latest,
        gross_profit_wei,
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

    let chain_id = provider
        .get_chain_id()
        .await
        .context("Failed to fetch chain_id")?;
    if chain_id != BASE_CHAIN_ID {
        bail!("Expected Base Mainnet chain_id {BASE_CHAIN_ID}, got {chain_id}");
    }

    let oracle_addr = Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?;
    let mut targets = cli.tx_hashes.clone();
    if targets.is_empty() {
        let latest = provider.get_block_number().await?;
        let block = provider
            .get_block_by_number(latest.into(), false.into())
            .await?
            .with_context(|| format!("Latest block {latest} not found"))?;
        for h in block.transactions.hashes().take(cli.sample_latest.max(1)) {
            targets.push(h);
        }
    }

    if targets.is_empty() {
        bail!("No transactions found to reconstruct");
    }

    info!(
        rpc = %redact_url_credentials(&cli.rpc_url),
        tx_count = targets.len(),
        "Starting read-only Phase 0.7.2 transaction cost reconstruction"
    );

    let mut results = Vec::with_capacity(targets.len());
    for tx_hash in targets {
        let breakdown =
            reconstruct_tx_cost_from_rpc(&provider, BASE_CHAIN_ID, tx_hash, Some(oracle_addr))
                .await?;
        if !cli.json_output {
            info!(
                tx = ?breakdown.tx_hash,
                block = ?breakdown.block_number,
                status = ?breakdown.status,
                l2_fee = ?breakdown.l2_execution_fee,
                priority_fee_per_gas = ?breakdown.priority_fee_per_gas,
                l1_data_fee = ?breakdown.l1_data_fee,
                total_actual_only_wei = ?breakdown.total_actual_only_wei,
                total_with_estimates_wei = ?breakdown.total_with_estimates_wei,
                completeness = ?breakdown.completeness,
                net_actual = ?cli.gross_profit_wei.and_then(|g| breakdown.net_profit_actual_wei(g)),
                "Reconstructed transaction cost"
            );
        }
        results.push(breakdown);
    }

    if cli.json_output {
        println!("{}", serde_json::to_string_pretty(&results)?);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args_tx_cost_reconstruct() {
        let tx = "0x1111111111111111111111111111111111111111111111111111111111111111";
        let cli = parse_cli_args([
            "tx_cost_reconstruct",
            "--rpc-url",
            "https://example.invalid",
            "--tx",
            tx,
            "--gross-wei",
            "5000000000",
            "--json",
        ])
        .unwrap();
        assert_eq!(cli.tx_hashes.len(), 1);
        assert_eq!(cli.gross_profit_wei, Some(5_000_000_000));
        assert!(cli.json_output);
    }
}
