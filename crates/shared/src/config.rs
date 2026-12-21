use alloy::primitives::Address;
use anyhow::{bail, Context, Result};
use std::env;
use std::fmt;
use std::str::FromStr;

pub const ANVIL_DEFAULT_KEY_0: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

/// Redacts embedded API keys, query-string tokens, and userinfo credentials from RPC/WS URLs
/// before logging or debug formatting.
pub fn redact_url_credentials(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    // Redact userinfo (e.g. https://user:pass@host -> https://[REDACTED]@host)
    if let Some(scheme_end) = s.find("://") {
        let rest_start = scheme_end + 3;
        if let Some(at_rel) = s[rest_start..].find('@') {
            let slash_rel = s[rest_start..].find('/').unwrap_or(usize::MAX);
            if at_rel < slash_rel {
                s = format!("{}[REDACTED]@{}", &s[..rest_start], &s[rest_start + at_rel + 1..]);
            }
        }
    }
    // Redact common provider API-key path prefixes (/v2/<key>, /v3/<key>, /apikey/<key>)
    for marker in ["/v2/", "/v3/", "/apikey/"] {
        if let Some(idx) = s.find(marker) {
            let key_start = idx + marker.len();
            if key_start < s.len() {
                let tail = s[key_start..].find(['/', '?', '#']).map(|o| &s[key_start + o..]).unwrap_or("");
                s = format!("{}{}[REDACTED]{}", &s[..idx], marker, tail);
            }
        }
    }
    // Redact query-string parameters if present
    if let Some(q_idx) = s.find('?') {
        s.truncate(q_idx);
        s.push_str("?[REDACTED]");
    }
    s
}

#[derive(Clone)]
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
    pub research_mode: bool,
}

impl fmt::Debug for SystemConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemConfig")
            .field("rpc_url", &redact_url_credentials(&self.rpc_url))
            .field("ws_url", &self.ws_url.as_deref().map(redact_url_credentials))
            .field("private_key", &"[REDACTED]")
            .field("contract_address", &self.contract_address)
            .field("balancer_vault", &self.balancer_vault)
            .field("dry_run", &self.dry_run)
            .field("research_mode", &self.research_mode)
            .field("min_net_profit_inr", &self.min_net_profit_inr)
            .field("max_gas_gwei", &self.max_gas_gwei)
            .finish_non_exhaustive()
    }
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
        let research_mode = env_or("RESEARCH_MODE", if dry_run { "true" } else { "false" })
            .eq_ignore_ascii_case("true");
        if research_mode && !dry_run {
            bail!("Refusing to start: RESEARCH_MODE=true prohibits live execution (DRY_RUN=false)");
        }
        let private_key = env::var("PRIVATE_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ANVIL_DEFAULT_KEY_0.to_string());

        if !dry_run && private_key.eq_ignore_ascii_case(ANVIL_DEFAULT_KEY_0) {
            bail!(
                "Refusing to start in live mode (DRY_RUN=false) with the public Anvil test private key"
            );
        }

        let chainlink_eth_usd = env::var("CHAINLINK_ETH_USD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let cfg = Self {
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
            research_mode,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates endpoints, EVM addresses, economic bounds, and research-mode broadcast locks.
    pub fn validate(&self) -> Result<()> {
        if self.research_mode && !self.dry_run {
            bail!("RESEARCH_MODE=true prohibits live execution (DRY_RUN=false)");
        }
        if !(self.rpc_url.starts_with("http://") || self.rpc_url.starts_with("https://")) {
            bail!("Invalid RPC_URL scheme (must be http:// or https://)");
        }
        if let Some(ws) = &self.ws_url {
            if !(ws.starts_with("ws://") || ws.starts_with("wss://")) {
                bail!("Invalid WS_URL scheme (must be ws:// or wss://)");
            }
        }

        let check_addr = |name: &str, val: &str| -> Result<Address> {
            Address::from_str(val).with_context(|| format!("Invalid EVM address for {name}: {val}"))
        };
        let contract = check_addr("CONTRACT_ADDRESS", &self.contract_address)?;
        check_addr("BALANCER_VAULT", &self.balancer_vault)?;
        check_addr("MULTICALL3", &self.multicall3)?;
        check_addr("GAS_PRICE_ORACLE", &self.gas_price_oracle)?;
        check_addr("ROUTER_A", &self.router_a)?;
        check_addr("ROUTER_B", &self.router_b)?;
        check_addr("FACTORY_A", &self.factory_a)?;
        check_addr("FACTORY_B", &self.factory_b)?;
        check_addr("WETH_ADDRESS", &self.weth_address)?;

        if self.target_tokens.is_empty() {
            bail!("TARGET_TOKENS cannot be empty");
        }
        for (i, t) in self.target_tokens.iter().enumerate() {
            check_addr(&format!("TARGET_TOKENS[{i}]"), t)?;
        }
        for (name, opt) in [
            ("UNISWAP_V3_QUOTER", &self.uniswap_v3_quoter),
            ("UNISWAP_V3_ROUTER", &self.uniswap_v3_router),
            ("AERODROME_ROUTER", &self.aerodrome_router),
            ("AERODROME_FACTORY", &self.aerodrome_factory),
            ("AERO_CL_QUOTER", &self.aero_cl_quoter),
            ("AERO_CL_ROUTER", &self.aero_cl_router),
            ("CHAINLINK_ETH_USD", &self.chainlink_eth_usd),
        ] {
            if let Some(v) = opt {
                check_addr(name, v)?;
            }
        }

        if self.loan_sizes_wei.is_empty() || self.loan_sizes_wei.iter().any(|&w| w == 0) {
            bail!("LOAN_SIZES_WEI must be non-empty and contain only > 0 values");
        }
        if self.flash_loan_fee_bps > 10_000 {
            bail!("FLASH_LOAN_FEE_BPS={} exceeds 10,000 bps", self.flash_loan_fee_bps);
        }
        if !self.eth_inr_rate.is_finite() || self.eth_inr_rate <= 0.0 {
            bail!("ETH_INR_RATE must be finite and > 0");
        }
        if !self.usd_inr_rate.is_finite() || self.usd_inr_rate <= 0.0 {
            bail!("USD_INR_RATE must be finite and > 0");
        }
        if !self.min_net_profit_inr.is_finite() || self.min_net_profit_inr < 0.0 {
            bail!("MIN_NET_PROFIT_INR must be finite and >= 0");
        }
        if !self.max_gas_gwei.is_finite() || self.max_gas_gwei <= 0.0 {
            bail!("MAX_GAS_GWEI must be finite and > 0");
        }
        if !self.prior_win_rate.is_finite() || self.prior_win_rate <= 0.0 || self.prior_win_rate > 1.0 {
            bail!("PRIOR_WIN_RATE must be in (0.0, 1.0]");
        }
        if self.max_signal_age_blocks == 0 {
            bail!("MAX_SIGNAL_AGE_BLOCKS must be >= 1");
        }
        if self.max_daily_reverts == 0 {
            bail!("MAX_DAILY_REVERTS must be >= 1");
        }
        if !self.dry_run {
            if contract == Address::ZERO {
                bail!("Live mode (DRY_RUN=false) requires non-zero CONTRACT_ADDRESS");
            }
            if self.private_key.eq_ignore_ascii_case(ANVIL_DEFAULT_KEY_0) {
                bail!("Live mode (DRY_RUN=false) forbids the public Anvil test private key");
            }
        }
        Ok(())
    }
}

fn required_env(key: &str) -> Result<String> {
    env::var(key).with_context(|| format!("Missing required environment variable: {key}"))
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_valid_cfg() -> SystemConfig {
        SystemConfig {
            rpc_url: "https://base-mainnet.g.alchemy.com/v2/secret_api_key_123".to_string(),
            ws_url: Some("wss://base-mainnet.g.alchemy.com/v2/secret_ws_key_456".to_string()),
            private_key: ANVIL_DEFAULT_KEY_0.to_string(),
            contract_address: "0x0000000000000000000000000000000000000000".to_string(),
            balancer_vault: "0xBA12222222228d8Ba445958a75a0704d566BF2C8".to_string(),
            multicall3: "0xcA11bde05977b3631167028862bE2a173976CA11".to_string(),
            gas_price_oracle: "0x420000000000000000000000000000000000000F".to_string(),
            uniswap_v3_quoter: None,
            uniswap_v3_router: None,
            aerodrome_router: None,
            aerodrome_factory: None,
            aero_cl_quoter: None,
            aero_cl_router: None,
            enable_factory_scan: false,
            router_a: "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24".to_string(),
            router_b: "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43".to_string(),
            factory_a: "0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6".to_string(),
            factory_b: "0xFDa619b6d20975be80A10332cD39b9a4b0FAa8BB".to_string(),
            weth_address: "0x4200000000000000000000000000000000000006".to_string(),
            target_tokens: vec!["0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913".to_string()],
            loan_sizes_wei: vec![5_000_000_000_000_000],
            flash_loan_fee_bps: 0,
            dex_fee_bps: 60,
            poll_interval_ms: 3000,
            multicall_pace_ms: 120,
            multicall_max_concurrent: 4,
            eth_inr_rate: 127_000.0,
            usd_inr_rate: 85.0,
            chainlink_eth_usd: None,
            min_net_profit_inr: 1.0,
            max_gas_gwei: 0.5,
            max_daily_reverts: 3,
            max_signal_age_blocks: 2,
            prior_win_rate: 0.05,
            scale_out_target_inr: 1500.0,
            tax_db_path: "trades.db".to_string(),
            tax_csv_path: "trades_vda.csv".to_string(),
            dry_run: true,
            research_mode: true,
        }
    }

    #[test]
    fn test_redact_url_and_config_debug_hides_secrets() {
        assert_eq!(
            redact_url_credentials("https://base-mainnet.g.alchemy.com/v2/alch_secret123"),
            "https://base-mainnet.g.alchemy.com/v2/[REDACTED]"
        );
        assert_eq!(
            redact_url_credentials("https://user:pass@rpc.example.com/rpc?apikey=xyz"),
            "https://[REDACTED]@rpc.example.com/rpc?[REDACTED]"
        );

        let cfg = sample_valid_cfg();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(ANVIL_DEFAULT_KEY_0), "Debug output must never expose private_key");
        assert!(!dbg.contains("secret_api_key_123"), "Debug output must redact rpc_url key");
        assert!(!dbg.contains("secret_ws_key_456"), "Debug output must redact ws_url key");
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn test_config_validation_rejects_unsafe_and_invalid_inputs() {
        let base = sample_valid_cfg();
        assert!(base.validate().is_ok());

        // Research mode + dry_run=false MUST fail closed
        let mut live_in_research = base.clone();
        live_in_research.dry_run = false;
        assert!(live_in_research.validate().is_err());

        // Invalid RPC/WS schemes
        let mut bad_rpc = base.clone();
        bad_rpc.rpc_url = "ftp://mainnet.base.org".to_string();
        assert!(bad_rpc.validate().is_err());

        let mut bad_ws = base.clone();
        bad_ws.ws_url = Some("https://mainnet.base.org".to_string());
        assert!(bad_ws.validate().is_err());

        // Invalid address
        let mut bad_addr = base.clone();
        bad_addr.balancer_vault = "0xNOT_AN_ADDRESS".to_string();
        assert!(bad_addr.validate().is_err());

        // Unsafe numeric bounds
        let mut bad_win = base.clone();
        bad_win.prior_win_rate = 1.5;
        assert!(bad_win.validate().is_err());

        let mut bad_usd = base.clone();
        bad_usd.usd_inr_rate = f64::NAN;
        assert!(bad_usd.validate().is_err());

        // Live mode with zero contract or Anvil key MUST fail closed
        let mut live_zero = base.clone();
        live_zero.research_mode = false;
        live_zero.dry_run = false;
        assert!(live_zero.validate().is_err());
    }
}
