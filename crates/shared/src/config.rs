use anyhow::{Context, Result};
use std::env;

pub const ANVIL_DEFAULT_KEY_0: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

#[derive(Debug, Clone)]
pub struct SystemConfig {
    pub rpc_url: String,
    pub ws_url: Option<String>,
    pub private_key: String,
    pub contract_address: String,
    pub balancer_vault: String,
    pub multicall3: String,
    pub gas_price_oracle: String,
    pub uniswap_v3_quoter: Option<String>,
    pub uniswap_v3_router: Option<String>,
    pub aerodrome_router: Option<String>,
    pub aerodrome_factory: Option<String>,
    pub aero_cl_quoter: Option<String>,
    pub aero_cl_router: Option<String>,
    pub enable_factory_scan: bool,
    pub router_a: String,
    pub router_b: String,
    pub factory_a: String,
    pub factory_b: String,
    pub weth_address: String,
    pub target_tokens: Vec<String>,
    pub loan_sizes_wei: Vec<u128>,
    pub flash_loan_fee_bps: u128,
    pub dex_fee_bps: u128,
    pub poll_interval_ms: u64,
    pub multicall_pace_ms: u64,
    pub multicall_max_concurrent: usize,
    pub eth_inr_rate: f64,
    pub usd_inr_rate: f64,
    pub chainlink_eth_usd: Option<String>,
    pub min_net_profit_inr: f64,
    pub max_gas_gwei: f64,
    pub max_daily_reverts: u32,
    pub max_signal_age_blocks: u64,
    pub prior_win_rate: f64,
    pub scale_out_target_inr: f64,
    pub tax_db_path: String,
    pub tax_csv_path: String,
    pub dry_run: bool,
}

impl SystemConfig {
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

        let loan_sizes_wei = match env::var("LOAN_SIZES_WEI") {
            Ok(list) if !list.trim().is_empty() => list
                .split(',')
                .filter_map(|s| s.trim().parse::<u128>().ok())
                .collect(),
            _ => vec![env_or("LOAN_AMOUNT_WEI", "1000000000000000000")
                .parse()
                .context("Invalid LOAN_AMOUNT_WEI")?],
        };

        let ws_url = env::var("WS_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let uniswap_v3_quoter = env::var("UNISWAP_V3_QUOTER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let uniswap_v3_router = env::var("UNISWAP_V3_ROUTER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let aerodrome_router = env::var("AERODROME_ROUTER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let aerodrome_factory = env::var("AERODROME_FACTORY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let aero_cl_quoter = env::var("AERO_CL_QUOTER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let aero_cl_router = env::var("AERO_CL_ROUTER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let dry_run = env_or("DRY_RUN", "true").eq_ignore_ascii_case("true");
        let private_key = env::var("PRIVATE_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ANVIL_DEFAULT_KEY_0.to_string());

        if !dry_run && private_key.eq_ignore_ascii_case(ANVIL_DEFAULT_KEY_0) {
            anyhow::bail!(
                "Refusing to start in live mode (DRY_RUN=false) with the public Anvil test private key"
            );
        }

        let chainlink_eth_usd = env::var("CHAINLINK_ETH_USD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Ok(Self {
            rpc_url: required_env("RPC_URL")?,
            ws_url,
            private_key,
            contract_address: required_env("CONTRACT_ADDRESS")?,
            balancer_vault: env_or(
                "BALANCER_VAULT",
                "0xBA12222222228d8Ba445958a75a0704d566BF2C8",
            ),
            multicall3: env_or(
                "MULTICALL3",
                "0xcA11bde05977b3631167028862bE2a173976CA11",
            ),
            gas_price_oracle: env_or(
                "GAS_PRICE_ORACLE",
                "0x420000000000000000000000000000000000000F",
            ),
            uniswap_v3_quoter,
            uniswap_v3_router,
            aerodrome_router,
            aerodrome_factory,
            aero_cl_quoter,
            aero_cl_router,
            enable_factory_scan: env_or("ENABLE_FACTORY_SCAN", "false").eq_ignore_ascii_case("true"),
            router_a: required_env("ROUTER_A")?,
            router_b: required_env("ROUTER_B")?,
            factory_a: env_or(
                "FACTORY_A",
                "0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6",
            ),
            factory_b: env_or(
                "FACTORY_B",
                "0xFDa619b6d20975be80A10332cD39b9a4b0FAa8BB",
            ),
            weth_address: required_env("WETH_ADDRESS")?,
            target_tokens,
            loan_sizes_wei,
            flash_loan_fee_bps: env_or("FLASH_LOAN_FEE_BPS", "0")
                .parse()
                .context("Invalid FLASH_LOAN_FEE_BPS")?,
            dex_fee_bps: env_or("DEX_FEE_BPS", "60")
                .parse()
                .context("Invalid DEX_FEE_BPS")?,
            poll_interval_ms: env_or("POLL_INTERVAL_MS", "3000")
                .parse()
                .context("Invalid POLL_INTERVAL_MS")?,
            multicall_pace_ms: env_or("MULTICALL_PACE_MS", "120")
                .parse()
                .context("Invalid MULTICALL_PACE_MS")?,
            multicall_max_concurrent: env_or("MULTICALL_MAX_CONCURRENT", "4")
                .parse::<usize>()
                .context("Invalid MULTICALL_MAX_CONCURRENT")?
                .max(1),
            eth_inr_rate: env_or("ETH_INR_RATE", "300000.0")
                .parse()
                .context("Invalid ETH_INR_RATE")?,
            usd_inr_rate: env_or("USD_INR_RATE", "85.0")
                .parse()
                .context("Invalid USD_INR_RATE")?,
            chainlink_eth_usd,
            min_net_profit_inr: env_or("MIN_NET_PROFIT_INR", "1.0")
                .parse()
                .context("Invalid MIN_NET_PROFIT_INR")?,
            max_gas_gwei: env_or("MAX_GAS_GWEI", "0.5")
                .parse()
                .context("Invalid MAX_GAS_GWEI")?,
            max_daily_reverts: env_or("MAX_DAILY_REVERTS", "3")
                .parse()
                .context("Invalid MAX_DAILY_REVERTS")?,
            max_signal_age_blocks: env_or("MAX_SIGNAL_AGE_BLOCKS", "2")
                .parse()
                .context("Invalid MAX_SIGNAL_AGE_BLOCKS")?,
            prior_win_rate: env_or("PRIOR_WIN_RATE", "0.05")
                .parse()
                .context("Invalid PRIOR_WIN_RATE")?,
            scale_out_target_inr: env_or("SCALE_OUT_TARGET_INR", "1500.0")
                .parse()
                .context("Invalid SCALE_OUT_TARGET_INR")?,
            tax_db_path: env_or("TAX_DB_PATH", "trades.db"),
            tax_csv_path: env_or("TAX_CSV_PATH", "trades_vda.csv"),
            dry_run,
        })
    }
}

fn required_env(key: &str) -> Result<String> {
    env::var(key).with_context(|| format!("Missing required environment variable: {key}"))
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}
