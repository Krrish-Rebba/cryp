use anyhow::{Context, Result};
use std::env;

#[derive(Debug, Clone)]
pub struct BotConfig {
    pub rpc_url: String,
    pub ws_url: Option<String>,
    pub private_key: String,
    pub contract_address: String,
    pub router_a: String,
    pub router_b: String,
    pub weth_address: String,
    pub target_tokens: Vec<String>,
    pub loan_amount_wei: u128,
    pub min_post_tax_profit_wei: u128,
    pub aave_fee_bps: u128,
    pub poll_interval_ms: u64,
    pub eth_inr_rate: f64,
    pub tax_db_path: String,
    pub tax_csv_path: String,
    pub dry_run: bool,
}

impl BotConfig {
    pub fn from_env() -> Result<Self> {
        dotenvy::dotenv().ok();

        let target_tokens = match env::var("TARGET_TOKENS") {
            Ok(list) if !list.trim().is_empty() => list
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => vec![required_env("TARGET_TOKEN")?],
        };

        let ws_url = env::var("WS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Ok(Self {
            rpc_url: required_env("RPC_URL")?,
            ws_url,
            private_key: required_env("PRIVATE_KEY")?,
            contract_address: required_env("CONTRACT_ADDRESS")?,
            router_a: required_env("ROUTER_A")?,
            router_b: required_env("ROUTER_B")?,
            weth_address: required_env("WETH_ADDRESS")?,
            target_tokens,
            loan_amount_wei: env_or("LOAN_AMOUNT_WEI", "1000000000000000000")
                .parse()
                .context("Invalid LOAN_AMOUNT_WEI")?,
            min_post_tax_profit_wei: env_or("MIN_POST_TAX_PROFIT_WEI", "2000000000000000")
                .parse()
                .context("Invalid MIN_POST_TAX_PROFIT_WEI")?,
            aave_fee_bps: env_or("AAVE_FEE_BPS", "5")
                .parse()
                .context("Invalid AAVE_FEE_BPS")?,
            poll_interval_ms: env_or("POLL_INTERVAL_MS", "3000")
                .parse()
                .context("Invalid POLL_INTERVAL_MS")?,
            eth_inr_rate: env_or("ETH_INR_RATE", "300000.0")
                .parse()
                .context("Invalid ETH_INR_RATE")?,
            tax_db_path: env_or("TAX_DB_PATH", "trades.db"),
            tax_csv_path: env_or("TAX_CSV_PATH", "trades_vda.csv"),
            dry_run: env_or("DRY_RUN", "true").eq_ignore_ascii_case("true"),
        })
    }
}

fn required_env(key: &str) -> Result<String> {
    env::var(key).with_context(|| format!("Missing required environment variable: {key}"))
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}
