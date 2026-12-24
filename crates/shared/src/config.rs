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
                s = format!(
                    "{}[REDACTED]@{}",
                    &s[..rest_start],
                    &s[rest_start + at_rel + 1..]
                );
            }
        }
    }
    // Redact common provider API-key path prefixes (/v2/<key>, /v3/<key>, /apikey/<key>)
    for marker in ["/v2/", "/v3/", "/apikey/"] {
        if let Some(idx) = s.find(marker) {
            let key_start = idx + marker.len();
            if key_start < s.len() {
                let tail = s[key_start..]
                    .find(['/', '?', '#'])
                    .map(|o| &s[key_start + o..])
                    .unwrap_or("");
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
    pub acquisition_from_block: Option<u64>,
    pub acquisition_to_block: Option<u64>,
    pub acquisition_dataset_kind: String,
    pub dry_run: bool,
    pub research_mode: bool,
}

impl fmt::Debug for SystemConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemConfig")
            .field("rpc_url", &redact_url_credentials(&self.rpc_url))
            .field(
                "ws_url",
                &self.ws_url.as_deref().map(redact_url_credentials),
            )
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

/// Strictly parses a boolean environment value: accepts only `"true"` or `"false"`
/// (case-insensitive after trimming whitespace). Rejects empty strings, typos (`"treu"`),
/// `"1"`, `"0"`, `"yes"`, etc.
pub fn parse_strict_bool(var_name: &str, raw: &str) -> Result<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if trimmed.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        bail!(
            "Invalid boolean for {var_name}: expected 'true' or 'false', got {:?}",
            raw
        );
    }
}

/// Strictly parses comma-separated `LOAN_SIZES_WEI` values.
/// Rejects empty strings, empty entries (`"100,,200"`), non-`u128` entries, and zero values,
/// reporting the offending entry index on failure.
pub fn parse_loan_sizes_wei(raw: &str) -> Result<Vec<u128>> {
    if raw.trim().is_empty() {
        bail!("LOAN_SIZES_WEI cannot be empty when set");
    }
    let mut out = Vec::new();
    for (idx, part) in raw.split(',').enumerate() {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            bail!("Invalid LOAN_SIZES_WEI entry at index {idx}: empty entry");
        }
        let val = trimmed
            .parse::<u128>()
            .with_context(|| format!("Invalid LOAN_SIZES_WEI entry at index {idx}"))?;
        if val == 0 {
            bail!("Invalid LOAN_SIZES_WEI entry at index {idx}: must be > 0");
        }
        out.push(val);
    }
    Ok(out)
}

/// Strictly parses comma-separated `TARGET_TOKENS` addresses.
/// Rejects empty strings and empty entries (`"0xaaa,,0xbbb"`), reporting the offending entry index.
pub fn parse_target_tokens(raw: &str) -> Result<Vec<String>> {
    if raw.trim().is_empty() {
        bail!("TARGET_TOKENS cannot be empty when set");
    }
    let mut out = Vec::new();
    for (idx, part) in raw.split(',').enumerate() {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            bail!("Invalid TARGET_TOKENS entry at index {idx}: empty entry");
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

impl SystemConfig {
    pub fn from_env() -> Result<Self> {
        dotenvy::dotenv().ok();
        Self::from_env_with_lookup(|k| env::var(k))
    }

    pub fn from_env_with_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> std::result::Result<String, env::VarError>,
    {
        let get_opt = |key: &str| -> Option<String> {
            lookup(key)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let get_or = |key: &str, default: &str| -> String {
            match lookup(key) {
                Ok(v) => v,
                Err(_) => default.to_string(),
            }
        };
        let req = |key: &str| -> Result<String> {
            lookup(key).with_context(|| format!("Missing required environment variable: {key}"))
        };

        let target_tokens = match lookup("TARGET_TOKENS") {
            Ok(list) => parse_target_tokens(&list)?,
            Err(_) => vec![req("TARGET_TOKEN")?],
        };

        let loan_sizes_wei = match lookup("LOAN_SIZES_WEI") {
            Ok(list) => parse_loan_sizes_wei(&list)?,
            Err(_) => {
                let single: u128 = get_or("LOAN_AMOUNT_WEI", "1000000000000000000")
                    .trim()
                    .parse()
                    .context("Invalid LOAN_AMOUNT_WEI")?;
                if single == 0 {
                    bail!("LOAN_AMOUNT_WEI must be > 0");
                }
                vec![single]
            }
        };

        let ws_url = get_opt("WS_URL");
        let uniswap_v3_quoter = get_opt("UNISWAP_V3_QUOTER");
        let uniswap_v3_router = get_opt("UNISWAP_V3_ROUTER");
        let aerodrome_router = get_opt("AERODROME_ROUTER");
        let aerodrome_factory = get_opt("AERODROME_FACTORY");
        let aero_cl_quoter = get_opt("AERO_CL_QUOTER");
        let aero_cl_router = get_opt("AERO_CL_ROUTER");

        let dry_run = match lookup("DRY_RUN") {
            Ok(v) => parse_strict_bool("DRY_RUN", &v)?,
            Err(_) => true,
        };
        let research_mode = match lookup("RESEARCH_MODE") {
            Ok(v) => parse_strict_bool("RESEARCH_MODE", &v)?,
            Err(_) => dry_run,
        };
        if research_mode && !dry_run {
            bail!("Refusing to start: RESEARCH_MODE=true prohibits live execution (DRY_RUN=false)");
        }
        let enable_factory_scan = match lookup("ENABLE_FACTORY_SCAN") {
            Ok(v) => parse_strict_bool("ENABLE_FACTORY_SCAN", &v)?,
            Err(_) => false,
        };

        let private_key = get_opt("PRIVATE_KEY").unwrap_or_else(|| ANVIL_DEFAULT_KEY_0.to_string());

        if !dry_run && private_key.eq_ignore_ascii_case(ANVIL_DEFAULT_KEY_0) {
            bail!(
                "Refusing to start in live mode (DRY_RUN=false) with the public Anvil test private key"
            );
        }

        let chainlink_eth_usd = get_opt("CHAINLINK_ETH_USD");

        let cfg = Self {
            rpc_url: req("RPC_URL")?,
            ws_url,
            private_key,
            contract_address: req("CONTRACT_ADDRESS")?,
            balancer_vault: get_or(
                "BALANCER_VAULT",
                "0xBA12222222228d8Ba445958a75a0704d566BF2C8",
            ),
            multicall3: get_or("MULTICALL3", "0xcA11bde05977b3631167028862bE2a173976CA11"),
            gas_price_oracle: get_or(
                "GAS_PRICE_ORACLE",
                "0x420000000000000000000000000000000000000F",
            ),
            uniswap_v3_quoter,
            uniswap_v3_router,
            aerodrome_router,
            aerodrome_factory,
            aero_cl_quoter,
            aero_cl_router,
            enable_factory_scan,
            router_a: req("ROUTER_A")?,
            router_b: req("ROUTER_B")?,
            factory_a: get_or("FACTORY_A", "0x8909Dc15e40173Ff4699343b6eB8132c65e18eC6"),
            factory_b: get_or("FACTORY_B", "0xFDa619b6d20975be80A10332cD39b9a4b0FAa8BB"),
            weth_address: req("WETH_ADDRESS")?,
            target_tokens,
            loan_sizes_wei,
            flash_loan_fee_bps: get_or("FLASH_LOAN_FEE_BPS", "0")
                .parse()
                .context("Invalid FLASH_LOAN_FEE_BPS")?,
            dex_fee_bps: get_or("DEX_FEE_BPS", "60")
                .parse()
                .context("Invalid DEX_FEE_BPS")?,
            poll_interval_ms: get_or("POLL_INTERVAL_MS", "3000")
                .parse()
                .context("Invalid POLL_INTERVAL_MS")?,
            multicall_pace_ms: get_or("MULTICALL_PACE_MS", "120")
                .parse()
                .context("Invalid MULTICALL_PACE_MS")?,
            multicall_max_concurrent: get_or("MULTICALL_MAX_CONCURRENT", "4")
                .parse::<usize>()
                .context("Invalid MULTICALL_MAX_CONCURRENT")?,
            eth_inr_rate: get_or("ETH_INR_RATE", "300000.0")
                .parse()
                .context("Invalid ETH_INR_RATE")?,
            usd_inr_rate: get_or("USD_INR_RATE", "85.0")
                .parse()
                .context("Invalid USD_INR_RATE")?,
            chainlink_eth_usd,
            min_net_profit_inr: get_or("MIN_NET_PROFIT_INR", "1.0")
                .parse()
                .context("Invalid MIN_NET_PROFIT_INR")?,
            max_gas_gwei: get_or("MAX_GAS_GWEI", "0.5")
                .parse()
                .context("Invalid MAX_GAS_GWEI")?,
            max_daily_reverts: get_or("MAX_DAILY_REVERTS", "3")
                .parse()
                .context("Invalid MAX_DAILY_REVERTS")?,
            max_signal_age_blocks: get_or("MAX_SIGNAL_AGE_BLOCKS", "2")
                .parse()
                .context("Invalid MAX_SIGNAL_AGE_BLOCKS")?,
            prior_win_rate: get_or("PRIOR_WIN_RATE", "0.05")
                .parse()
                .context("Invalid PRIOR_WIN_RATE")?,
            scale_out_target_inr: get_or("SCALE_OUT_TARGET_INR", "1500.0")
                .parse()
                .context("Invalid SCALE_OUT_TARGET_INR")?,
            tax_db_path: get_or("TAX_DB_PATH", "trades.db"),
            tax_csv_path: get_or("TAX_CSV_PATH", "trades_vda.csv"),
            acquisition_from_block: match get_opt("ACQUISITION_FROM_BLOCK") {
                Some(v) => Some(v.parse::<u64>().context("Invalid ACQUISITION_FROM_BLOCK")?),
                None => None,
            },
            acquisition_to_block: match get_opt("ACQUISITION_TO_BLOCK") {
                Some(v) => Some(v.parse::<u64>().context("Invalid ACQUISITION_TO_BLOCK")?),
                None => None,
            },
            acquisition_dataset_kind: get_or("ACQUISITION_DATASET_KIND", "shadow_realtime_monitor"),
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
            bail!(
                "FLASH_LOAN_FEE_BPS={} exceeds 10,000 bps",
                self.flash_loan_fee_bps
            );
        }
        if self.dex_fee_bps > 10_000 {
            bail!("DEX_FEE_BPS={} exceeds 10,000 bps (100%)", self.dex_fee_bps);
        }
        if self.poll_interval_ms == 0 {
            bail!("POLL_INTERVAL_MS must be >= 1 ms");
        }
        // MULTICALL_PACE_MS == 0 is explicitly permitted for uncapped local/dedicated RPCs;
        // rate-limited public/free-tier RPCs should set a positive pace (default 120 ms).
        if self.multicall_max_concurrent == 0 {
            bail!("MULTICALL_MAX_CONCURRENT must be >= 1 (zero is not permitted)");
        }
        if !self.scale_out_target_inr.is_finite() || self.scale_out_target_inr <= 0.0 {
            bail!("SCALE_OUT_TARGET_INR must be finite and > 0");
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
        if !self.prior_win_rate.is_finite()
            || self.prior_win_rate <= 0.0
            || self.prior_win_rate > 1.0
        {
            bail!("PRIOR_WIN_RATE must be in (0.0, 1.0]");
        }
        if self.max_signal_age_blocks == 0 {
            bail!("MAX_SIGNAL_AGE_BLOCKS must be >= 1");
        }
        if self.max_daily_reverts == 0 {
            bail!("MAX_DAILY_REVERTS must be >= 1");
        }
        if self.acquisition_dataset_kind.trim().is_empty() {
            bail!("ACQUISITION_DATASET_KIND cannot be empty");
        }
        match (self.acquisition_from_block, self.acquisition_to_block) {
            (None, Some(_)) => {
                bail!("ACQUISITION_TO_BLOCK requires ACQUISITION_FROM_BLOCK to be set");
            }
            (Some(from), Some(to)) if to < from => {
                bail!("Invalid acquisition range: ACQUISITION_TO_BLOCK ({to}) < ACQUISITION_FROM_BLOCK ({from})");
            }
            _ => {}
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
            acquisition_from_block: None,
            acquisition_to_block: None,
            acquisition_dataset_kind: "shadow_realtime_monitor".to_string(),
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
        assert!(
            !dbg.contains(ANVIL_DEFAULT_KEY_0),
            "Debug output must never expose private_key"
        );
        assert!(
            !dbg.contains("secret_api_key_123"),
            "Debug output must redact rpc_url key"
        );
        assert!(
            !dbg.contains("secret_ws_key_456"),
            "Debug output must redact ws_url key"
        );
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

        // Numeric bounds: DEX_FEE_BPS, POLL_INTERVAL_MS, MULTICALL_MAX_CONCURRENT, SCALE_OUT_TARGET_INR
        let mut bad_dex = base.clone();
        bad_dex.dex_fee_bps = 10_001;
        assert!(bad_dex.validate().is_err());

        let mut bad_poll = base.clone();
        bad_poll.poll_interval_ms = 0;
        assert!(bad_poll.validate().is_err());

        let mut bad_conc = base.clone();
        bad_conc.multicall_max_concurrent = 0;
        assert!(bad_conc.validate().is_err());

        let mut bad_scale = base.clone();
        bad_scale.scale_out_target_inr = 0.0;
        assert!(bad_scale.validate().is_err());

        // MULTICALL_PACE_MS=0 is explicitly permitted
        let mut zero_pace = base.clone();
        zero_pace.multicall_pace_ms = 0;
        assert!(zero_pace.validate().is_ok());
    }

    #[test]
    fn test_strict_boolean_parsing_and_loan_sizes() {
        for ok in ["true", "false", "TRUE", "False", " true ", " FALSE "] {
            assert!(
                parse_strict_bool("DRY_RUN", ok).is_ok(),
                "expected Ok for {ok:?}"
            );
        }
        for bad in ["", "   ", "treu", "yes", "1", "0", "on", "nope"] {
            assert!(
                parse_strict_bool("DRY_RUN", bad).is_err(),
                "expected Err for {bad:?}"
            );
        }

        // Valid multi-entry loan sizes
        assert_eq!(
            parse_loan_sizes_wei("100, 200,300").unwrap(),
            vec![100, 200, 300]
        );
        // Invalid middle entry -> error mentions index 1
        let err_mid = parse_loan_sizes_wei("100,INVALID,200")
            .unwrap_err()
            .to_string();
        assert!(err_mid.contains("index 1"), "got: {err_mid}");
        // Empty entry, empty list, negative, overflow, zero
        assert!(parse_loan_sizes_wei("100,,200").is_err());
        assert!(parse_loan_sizes_wei("").is_err());
        assert!(parse_loan_sizes_wei("-5").is_err());
        assert!(parse_loan_sizes_wei("999999999999999999999999999999999999999999").is_err());
        assert!(parse_loan_sizes_wei("100,0,200").is_err());
    }

    #[test]
    fn test_from_env_fail_closed_on_malformed_booleans_and_loan_sizes() {
        use std::collections::HashMap;

        let base_map = || -> HashMap<&'static str, &'static str> {
            HashMap::from([
                ("RPC_URL", "https://mainnet.base.org"),
                (
                    "CONTRACT_ADDRESS",
                    "0x1111111111111111111111111111111111111111",
                ),
                ("ROUTER_A", "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24"),
                ("ROUTER_B", "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43"),
                ("WETH_ADDRESS", "0x4200000000000000000000000000000000000006"),
                ("TARGET_TOKEN", "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"),
                (
                    "PRIVATE_KEY",
                    "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                ),
            ])
        };
        let lookup_of = |m: HashMap<&'static str, &'static str>| {
            move |k: &str| {
                m.get(k)
                    .map(|v| (*v).to_string())
                    .ok_or(env::VarError::NotPresent)
            }
        };

        // 1. DRY_RUN=treu with valid key MUST fail startup (never silently enter live mode!)
        let mut m1 = base_map();
        m1.insert("DRY_RUN", "treu");
        assert!(SystemConfig::from_env_with_lookup(lookup_of(m1)).is_err());

        // 2. DRY_RUN=false with invalid RESEARCH_MODE MUST fail startup
        let mut m2 = base_map();
        m2.insert("DRY_RUN", "false");
        m2.insert("RESEARCH_MODE", "maybe");
        assert!(SystemConfig::from_env_with_lookup(lookup_of(m2)).is_err());

        // 3. Invalid ENABLE_FACTORY_SCAN MUST fail startup
        let mut m3 = base_map();
        m3.insert("ENABLE_FACTORY_SCAN", "yes");
        assert!(SystemConfig::from_env_with_lookup(lookup_of(m3)).is_err());

        // 4. Malformed LOAN_SIZES_WEI MUST fail startup
        let mut m4 = base_map();
        m4.insert(
            "LOAN_SIZES_WEI",
            "1000000000000000,INVALID,2000000000000000",
        );
        assert!(SystemConfig::from_env_with_lookup(lookup_of(m4)).is_err());

        // 4b. Malformed TARGET_TOKENS with empty entry MUST fail startup and report index
        let mut m4b = base_map();
        m4b.insert(
            "TARGET_TOKENS",
            "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913,,0x4200000000000000000000000000000000000006",
        );
        let err_tok = SystemConfig::from_env_with_lookup(lookup_of(m4b))
            .unwrap_err()
            .to_string();
        assert!(err_tok.contains("index 1"), "got: {err_tok}");

        // 5. Valid dry_run/research config succeeds with defaults
        let cfg = SystemConfig::from_env_with_lookup(lookup_of(base_map())).unwrap();
        assert!(cfg.dry_run);
        assert!(cfg.research_mode);
        assert!(!cfg.enable_factory_scan);
    }
}
