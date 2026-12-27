use alloy::eips::BlockId;
use alloy::primitives::{keccak256, Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use shared::pool_state::PoolProtocol;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_PRIMARY_RPC: &str = "https://base-mainnet.public.blastapi.io";
const UNIV3_CANONICAL_RUNTIME_LEN: usize = 22_142;
const UNIV3_CANONICAL_MASKED_TEMPLATE: &[u8] =
    include_bytes!("../../fixtures/univ3_base_masked_template.bin");

// All 27 PUSH32 (0x7f) immutable 32-byte word-value start offsets empirically verified across
// Base Mainnet UniswapV3Pool deployments from factory 0x33128a8fc17869897dce68ed026d694621f6fdfd.
const UNIV3_FACTORY_SLOTS: &[usize] = &[8315, 8829, 10457];
const UNIV3_TOKEN0_SLOTS: &[usize] = &[2258, 4853, 6740, 7822, 9150, 15650];
const UNIV3_TOKEN1_SLOTS: &[usize] = &[4551, 6789, 7924, 9284, 10529, 15979];
const UNIV3_SELF_SLOTS: &[usize] = &[11259];
const UNIV3_FEE_SLOTS: &[usize] = &[3311, 6603, 6658, 10565];
const UNIV3_TICK_SPACING_SLOTS: &[usize] = &[3072, 10493, 19402, 19452];
const UNIV3_MAX_LIQ_SLOTS: &[usize] = &[8174, 19295, 19350];

const EIP1967_IMPL_SLOT: &str =
    "0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc";

sol! {
    #[sol(rpc)]
    interface ICommonPoolQuery5 {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function factory() external view returns (address);
    }

    #[sol(rpc)]
    interface IUniV2FactoryQuery5 {
        function getPair(address tokenA, address tokenB) external view returns (address);
    }

    #[sol(rpc)]
    interface IUniV3FactoryQuery5 {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address);
    }

    #[sol(rpc)]
    interface IAeroV2FactoryQuery5 {
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address);
    }

    #[sol(rpc)]
    interface IAeroCLFactoryQuery5 {
        function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address);
    }

    #[sol(rpc)]
    interface IUniV3FeeQuery5 {
        function fee() external view returns (uint24);
    }

    #[sol(rpc)]
    interface IAeroV2PoolQuery5 {
        function stable() external view returns (bool);
    }

    #[sol(rpc)]
    interface IAeroCLPoolQuery5 {
        function tickSpacing() external view returns (int24);
    }
}

#[derive(Debug, Deserialize)]
struct RegistryReport {
    snapshot_block: u64,
    tokens: Vec<RegistryToken>,
    validated_pools: Vec<RegistryPool>,
}

#[derive(Debug, Deserialize, Clone)]
struct RegistryToken {
    expected_symbol: String,
    symbol_lookup_status: String,
    symbol_matches_expected: Option<bool>,
    address: String,
}

#[derive(Debug, Deserialize, Clone)]
struct RegistryPool {
    pool: String,
    protocol: String,
    pair_label: String,
    token0_symbol: String,
    token1_symbol: String,
    factory: String,
    fee_or_tick_spacing: i32,
    stable: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PoolIdentityV5Record {
    block_number: u64,
    block_hash: String,
    pool: String,
    protocol: String,
    pair_label: String,
    runtime_code_hash: Option<String>,
    runtime_code_len_bytes: Option<usize>,
    verification_method: String,
    masked_template_hash: Option<String>,
    immutables_extracted_and_matched: Option<bool>,
    is_eip1167_minimal_proxy: bool,
    proxy_implementation: Option<String>,
    proxy_impl_code_len_bytes: Option<usize>,
    proxy_impl_code_hash: Option<String>,
    proxy_impl_verified: Option<bool>,
    factory_expected: String,
    factory_onchain: Option<String>,
    factory_reverse_pool: Option<String>,
    token0_onchain: Option<String>,
    token1_onchain: Option<String>,
    config_check_label: String,
    config_check_ok: Option<bool>,
    /// One of: VERIFIED | NOT_YET_DEPLOYED | INVALID_BYTECODE | UNEXPECTED_BYTECODE
    /// | FACTORY_MISMATCH | TOKEN_MISMATCH | CONFIG_MISMATCH | IMPLEMENTATION_MISMATCH
    /// | RPC_LOOKUP_FAILED | IDENTITY_INCOMPLETE
    status: String,
    error_or_limitation: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct OutcomeCounters {
    total_checks: usize,
    verified: usize,
    not_yet_deployed: usize,
    invalid_bytecode: usize,
    unexpected_bytecode: usize,
    factory_mismatch: usize,
    token_mismatch: usize,
    config_mismatch: usize,
    implementation_mismatch: usize,
    rpc_lookup_failed: usize,
    identity_incomplete: usize,
}

#[derive(Debug, Clone, Serialize)]
struct WindowSummary {
    window_label: String,
    block_number: u64,
    block_hash: String,
}

#[derive(Debug, Clone, Serialize)]
struct ProxyImplementationSummary {
    protocol: String,
    implementation_address: String,
    code_len_bytes: Option<usize>,
    code_hash: Option<String>,
    status: String,
}

#[derive(Debug, Clone, Serialize)]
struct MultiBlockEvalV5Report {
    chain_id: u64,
    phase: String,
    registry_source: String,
    primary_rpc_redacted: String,
    univ3_canonical_template_len_bytes: usize,
    univ3_canonical_masked_template_hash: String,
    univ3_immutable_slot_count: usize,
    windows_evaluated: Vec<WindowSummary>,
    outcome_counters: OutcomeCounters,
    outcomes_by_protocol: BTreeMap<String, OutcomeCounters>,
    proxy_implementations_checked: Vec<ProxyImplementationSummary>,
    distinct_runtime_code_hashes_by_protocol: BTreeMap<String, Vec<String>>,
    preserved_v4_historical_evidence: String,
    limitations: Vec<String>,
    records: Vec<PoolIdentityV5Record>,
}

fn is_token_eligible(t: &RegistryToken) -> bool {
    t.symbol_lookup_status == "OK" && t.symbol_matches_expected == Some(true)
}

fn parse_protocol(s: &str) -> Result<PoolProtocol> {
    match s {
        "UniswapV2" => Ok(PoolProtocol::UniswapV2),
        "UniswapV3" => Ok(PoolProtocol::UniswapV3),
        "AerodromeV2" => Ok(PoolProtocol::AerodromeV2),
        "AerodromeCL" => Ok(PoolProtocol::AerodromeCL),
        other => bail!("Unsupported protocol {other}"),
    }
}

fn redact_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let host = rest.split('/').next().unwrap_or("");
        format!("{scheme}://{host}")
    } else {
        url.to_string()
    }
}

fn decode_runtime_bytecode(
    code_res: Result<&str, &str>,
) -> Result<Vec<u8>, (&'static str, String)> {
    match code_res {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed == "0x" || trimmed == "0x0" || trimmed.is_empty() {
                return Err(("NOT_YET_DEPLOYED", "empty bytecode".to_string()));
            }
            let Some(hex_body) = trimmed.strip_prefix("0x") else {
                return Err(("INVALID_BYTECODE", "missing 0x prefix".to_string()));
            };
            if hex_body.is_empty()
                || hex_body.len() % 2 != 0
                || !hex_body.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Err((
                    "INVALID_BYTECODE",
                    "non-hex or odd-length bytecode".to_string(),
                ));
            }
            let mut out = Vec::with_capacity(hex_body.len() / 2);
            let bytes = hex_body.as_bytes();
            for i in (0..bytes.len()).step_by(2) {
                let s = std::str::from_utf8(&bytes[i..i + 2]).unwrap();
                let b = u8::from_str_radix(s, 16)
                    .map_err(|e| ("INVALID_BYTECODE", format!("hex decode failed: {e}")))?;
                out.push(b);
            }
            Ok(out)
        }
        Err(msg) => Err(("RPC_LOOKUP_FAILED", msg.to_string())),
    }
}

fn detect_eip1167_proxy_impl(bytecode: &[u8]) -> Option<Address> {
    const PREFIX: [u8; 10] = [0x36, 0x3d, 0x3d, 0x37, 0x3d, 0x3d, 0x3d, 0x36, 0x3d, 0x73];
    const SUFFIX: [u8; 15] = [
        0x5a, 0xf4, 0x3d, 0x82, 0x80, 0x3e, 0x90, 0x3d, 0x91, 0x60, 0x2b, 0x57, 0xfd, 0x5b, 0xf3,
    ];
    if bytecode.len() == 45 && bytecode[..10] == PREFIX && bytecode[30..] == SUFFIX {
        Some(Address::from_slice(&bytecode[10..30]))
    } else {
        None
    }
}

/// Official UniswapV3 `Tick.tickSpacingToMaxLiquidityPerTick(int24)`.
fn univ3_fee_to_tick_spacing(fee: u32) -> Result<i32> {
    match fee {
        100 => Ok(1),
        500 => Ok(10),
        3000 => Ok(60),
        10000 => Ok(200),
        other => bail!("unsupported UniswapV3 fee tier {other}"),
    }
}

fn univ3_max_liquidity_per_tick(tick_spacing: i32) -> Result<u128> {
    if tick_spacing <= 0 {
        bail!("tick_spacing must be positive");
    }
    let min_tick = (-887_272i32 / tick_spacing) * tick_spacing;
    let max_tick = (887_272i32 / tick_spacing) * tick_spacing;
    let num_ticks = (max_tick - min_tick)
        .checked_div(tick_spacing)
        .and_then(|v| v.checked_add(1))
        .context("num_ticks overflow")?;
    Ok(u128::MAX / (num_ticks as u128))
}

fn all_univ3_immutable_slots() -> Vec<usize> {
    let mut v = Vec::new();
    v.extend_from_slice(UNIV3_FACTORY_SLOTS);
    v.extend_from_slice(UNIV3_TOKEN0_SLOTS);
    v.extend_from_slice(UNIV3_TOKEN1_SLOTS);
    v.extend_from_slice(UNIV3_SELF_SLOTS);
    v.extend_from_slice(UNIV3_FEE_SLOTS);
    v.extend_from_slice(UNIV3_TICK_SPACING_SLOTS);
    v.extend_from_slice(UNIV3_MAX_LIQ_SLOTS);
    v
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UniV3TemplateCheck {
    template_match: bool,
    immutables_match: bool,
    masked_hash: String,
    reason: Option<String>,
}

/// Verifies a deployed UniswapV3 pool runtime bytecode against the canonical 22,142-byte
/// Base Mainnet template after validating all 27 PUSH32 immutable slots against expected values.
fn verify_univ3_runtime_bytecode(
    bytecode: &[u8],
    expected_pool: Address,
    expected_factory: Address,
    expected_token0: Address,
    expected_token1: Address,
    expected_fee: u32,
) -> UniV3TemplateCheck {
    let canonical_hash = format!("{:#x}", keccak256(UNIV3_CANONICAL_MASKED_TEMPLATE));
    if bytecode.len() != UNIV3_CANONICAL_RUNTIME_LEN {
        return UniV3TemplateCheck {
            template_match: false,
            immutables_match: false,
            masked_hash: canonical_hash,
            reason: Some(format!(
                "unexpected runtime len {} != {}",
                bytecode.len(),
                UNIV3_CANONICAL_RUNTIME_LEN
            )),
        };
    }

    let ts = match univ3_fee_to_tick_spacing(expected_fee) {
        Ok(v) => v,
        Err(e) => {
            return UniV3TemplateCheck {
                template_match: false,
                immutables_match: false,
                masked_hash: canonical_hash,
                reason: Some(e.to_string()),
            }
        }
    };
    let max_liq = match univ3_max_liquidity_per_tick(ts) {
        Ok(v) => v,
        Err(e) => {
            return UniV3TemplateCheck {
                template_match: false,
                immutables_match: false,
                masked_hash: canonical_hash,
                reason: Some(e.to_string()),
            }
        }
    };

    let mut masked = bytecode.to_vec();
    let slots = all_univ3_immutable_slots();
    for &s in &slots {
        if s == 0 || s + 32 > masked.len() || masked[s - 1] != 0x7f {
            return UniV3TemplateCheck {
                template_match: false,
                immutables_match: false,
                masked_hash: canonical_hash,
                reason: Some(format!("missing PUSH32 (0x7f) opcode before slot {s}")),
            };
        }
    }

    // 1. Validate every extracted immutable word matches expected pool configuration.
    let addr_word = |a: Address| -> [u8; 32] {
        let mut w = [0u8; 32];
        w[12..32].copy_from_slice(a.as_slice());
        w
    };
    let u128_word = |v: u128| -> [u8; 32] {
        let mut w = [0u8; 32];
        w[16..32].copy_from_slice(&v.to_be_bytes());
        w
    };
    let u32_word = |v: u32| -> [u8; 32] {
        let mut w = [0u8; 32];
        w[28..32].copy_from_slice(&v.to_be_bytes());
        w
    };

    let mut imm_err: Option<String> = None;
    let checks: [(&str, &[usize], [u8; 32]); 7] = [
        ("factory", UNIV3_FACTORY_SLOTS, addr_word(expected_factory)),
        ("token0", UNIV3_TOKEN0_SLOTS, addr_word(expected_token0)),
        ("token1", UNIV3_TOKEN1_SLOTS, addr_word(expected_token1)),
        ("self", UNIV3_SELF_SLOTS, addr_word(expected_pool)),
        ("fee", UNIV3_FEE_SLOTS, u32_word(expected_fee)),
        ("tickSpacing", UNIV3_TICK_SPACING_SLOTS, u32_word(ts as u32)),
        (
            "maxLiquidityPerTick",
            UNIV3_MAX_LIQ_SLOTS,
            u128_word(max_liq),
        ),
    ];
    'outer: for (label, offs, expected) in checks {
        for &s in offs {
            if bytecode[s..s + 32] != expected {
                imm_err = Some(format!("immutable mismatch for {label} at slot {s}"));
                break 'outer;
            }
        }
    }

    // 2. Zero all 27 immutable slots and verify exact keccak256 against canonical template.
    for &s in &slots {
        masked[s..s + 32].fill(0);
    }
    let got_hash = format!("{:#x}", keccak256(&masked));
    let tpl_ok = got_hash == canonical_hash;
    let imm_ok = imm_err.is_none();

    UniV3TemplateCheck {
        template_match: tpl_ok,
        immutables_match: imm_ok,
        masked_hash: got_hash,
        reason: if !tpl_ok {
            Some("masked runtime bytecode hash != canonical UniV3 template".to_string())
        } else {
            imm_err
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_v5_status(
    bytecode_err: Option<&'static str>,
    factory_match: bool,
    factory_reverse_match: bool,
    tokens_match: bool,
    config_ok: bool,
    impl_verified: Option<bool>,
    runtime_template_ok: bool,
    immutables_ok: bool,
) -> &'static str {
    if let Some(st) = bytecode_err {
        return st;
    }
    if !factory_match || !factory_reverse_match {
        return "FACTORY_MISMATCH";
    }
    if !tokens_match {
        return "TOKEN_MISMATCH";
    }
    if !config_ok {
        return "CONFIG_MISMATCH";
    }
    if impl_verified == Some(false) {
        return "IMPLEMENTATION_MISMATCH";
    }
    if !runtime_template_ok || !immutables_ok {
        return "UNEXPECTED_BYTECODE";
    }
    "VERIFIED"
}

fn bump_counter(c: &mut OutcomeCounters, status: &str) {
    c.total_checks += 1;
    match status {
        "VERIFIED" => c.verified += 1,
        "NOT_YET_DEPLOYED" => c.not_yet_deployed += 1,
        "INVALID_BYTECODE" => c.invalid_bytecode += 1,
        "UNEXPECTED_BYTECODE" => c.unexpected_bytecode += 1,
        "FACTORY_MISMATCH" => c.factory_mismatch += 1,
        "TOKEN_MISMATCH" => c.token_mismatch += 1,
        "CONFIG_MISMATCH" => c.config_mismatch += 1,
        "IMPLEMENTATION_MISMATCH" => c.implementation_mismatch += 1,
        "RPC_LOOKUP_FAILED" => c.rpc_lookup_failed += 1,
        _ => c.identity_incomplete += 1,
    }
}

async fn retry_rpc<F, Fut, T>(max_retries: usize, op: &str, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0usize;
    loop {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < max_retries => {
                attempt += 1;
                let backoff = 400u64 * (1u64 << attempt.min(4));
                eprintln!("WARN retry op={op} attempt={attempt} backoff_ms={backoff} err={e}");
                tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("{op} failed")),
        }
    }
}

fn parse_args() -> Result<(String, PathBuf, PathBuf)> {
    let mut primary = DEFAULT_PRIMARY_RPC.to_string();
    let mut registry =
        PathBuf::from("reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json");
    let mut output = PathBuf::from("reports/phase_0_8_0_2_6_4_univ3_runtime_identity.json");
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--primary-rpc" => {
                i += 1;
                primary = args.get(i).context("--primary-rpc")?.clone();
            }
            "--registry" => {
                i += 1;
                registry = PathBuf::from(args.get(i).context("--registry")?);
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).context("--output")?);
            }
            other => bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((primary, registry, output))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (primary_rpc, registry_path, output_path) = parse_args()?;
    let raw = std::fs::read_to_string(&registry_path)?;
    let reg: RegistryReport = serde_json::from_str(&raw)?;
    let provider = ProviderBuilder::new().on_http(primary_rpc.parse()?);
    let max_retries = 5usize;
    let _eip1967_slot = B256::from_str(EIP1967_IMPL_SLOT)?;

    let mut token_addrs: HashMap<String, Address> = HashMap::new();
    for t in &reg.tokens {
        if is_token_eligible(t) {
            token_addrs.insert(t.expected_symbol.clone(), Address::from_str(&t.address)?);
        }
    }
    let eligible_pools: Vec<RegistryPool> = reg
        .validated_pools
        .iter()
        .filter(|p| {
            token_addrs.contains_key(&p.token0_symbol) && token_addrs.contains_key(&p.token1_symbol)
        })
        .cloned()
        .collect();

    // Preserve exact same 3 windows as v4 for direct comparability.
    let windows: Vec<(&str, u64)> = vec![
        (
            "early_window_minus_2000",
            reg.snapshot_block.checked_sub(2000).context("underflow")?,
        ),
        (
            "middle_window_minus_1000",
            reg.snapshot_block.checked_sub(1000).context("underflow")?,
        ),
        ("late_window_snapshot", reg.snapshot_block),
    ];

    let mut window_summaries = Vec::new();
    let mut records = Vec::new();
    let mut total_counters = OutcomeCounters {
        total_checks: 0,
        verified: 0,
        not_yet_deployed: 0,
        invalid_bytecode: 0,
        unexpected_bytecode: 0,
        factory_mismatch: 0,
        token_mismatch: 0,
        config_mismatch: 0,
        implementation_mismatch: 0,
        rpc_lookup_failed: 0,
        identity_incomplete: 0,
    };
    let mut by_protocol: BTreeMap<String, OutcomeCounters> = BTreeMap::new();
    let mut distinct_hashes_by_proto: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut proxy_impl_cache: HashMap<(String, String), (Option<usize>, Option<String>, bool)> =
        HashMap::new();
    let mut proxy_impl_summaries: Vec<ProxyImplementationSummary> = Vec::new();

    for (wlabel, bnum) in &windows {
        let block_json: serde_json::Value = retry_rpc(max_retries, "mb5_get_block", || async {
            provider
                .raw_request(
                    "eth_getBlockByNumber".into(),
                    serde_json::json!([format!("0x{bnum:x}"), false]),
                )
                .await
                .map_err(Into::into)
        })
        .await?;
        let bhash_str = block_json
            .get("hash")
            .and_then(|v| v.as_str())
            .context("missing block hash")?
            .to_string();
        let bhash = B256::from_str(&bhash_str)?;
        let bid = BlockId::Hash(bhash.into());
        window_summaries.push(WindowSummary {
            window_label: wlabel.to_string(),
            block_number: *bnum,
            block_hash: bhash_str.clone(),
        });

        // Batched eth_getCode for all 92 pools at exact blockHash.
        let mut code_map: HashMap<String, Result<String, String>> = HashMap::new();
        for chunk in eligible_pools.chunks(23) {
            let mut batch = alloy::rpc::client::BatchRequest::new(provider.client());
            let mut waiters = Vec::with_capacity(chunk.len());
            for p in chunk {
                let tag = serde_json::json!({ "blockHash": bhash_str });
                let w = batch.add_call::<_, String>("eth_getCode", &(p.pool.clone(), tag))?;
                waiters.push((p, w));
            }
            match batch.send().await {
                Ok(()) => {
                    for (p, w) in waiters {
                        match w.await {
                            Ok(code) => {
                                code_map.insert(p.pool.clone(), Ok(code));
                            }
                            Err(e) => {
                                code_map.insert(p.pool.clone(), Err(e.to_string()));
                            }
                        }
                    }
                }
                Err(e) => {
                    for p in chunk {
                        code_map.insert(p.pool.clone(), Err(e.to_string()));
                    }
                }
            }
        }

        // First collect decoded code for non-proxy pools (UniswapV2).
        let mut univ2_hashes: BTreeMap<String, usize> = BTreeMap::new();
        for p in eligible_pools.iter().filter(|p| p.protocol == "UniswapV2") {
            if let Some(Ok(raw_c)) = code_map.get(&p.pool) {
                if let Ok(bytes) = decode_runtime_bytecode(Ok(raw_c.as_str())) {
                    let h = format!("{:#x}", keccak256(&bytes));
                    *univ2_hashes.entry(h).or_default() += 1;
                }
            }
        }
        let dominant_univ2_hash = univ2_hashes
            .iter()
            .max_by_key(|(_, c)| *c)
            .map(|(h, _)| h.clone());

        for p in &eligible_pools {
            let p_addr = Address::from_str(&p.pool)?;
            let expected_fac = Address::from_str(&p.factory)?;
            let expected_t0 = token_addrs[&p.token0_symbol];
            let expected_t1 = token_addrs[&p.token1_symbol];
            let _proto = parse_protocol(&p.protocol)?;

            let raw_code_res = code_map
                .get(&p.pool)
                .map(|r| r.as_deref().map_err(|s| s.as_str()))
                .unwrap_or(Err("missing from code_map"));

            let decoded = match decode_runtime_bytecode(raw_code_res) {
                Ok(b) => b,
                Err((st, msg)) => {
                    let rec = PoolIdentityV5Record {
                        block_number: *bnum,
                        block_hash: bhash_str.clone(),
                        pool: p.pool.clone(),
                        protocol: p.protocol.clone(),
                        pair_label: p.pair_label.clone(),
                        runtime_code_hash: None,
                        runtime_code_len_bytes: None,
                        verification_method: "bytecode_decode".to_string(),
                        masked_template_hash: None,
                        immutables_extracted_and_matched: None,
                        is_eip1167_minimal_proxy: false,
                        proxy_implementation: None,
                        proxy_impl_code_len_bytes: None,
                        proxy_impl_code_hash: None,
                        proxy_impl_verified: None,
                        factory_expected: p.factory.clone(),
                        factory_onchain: None,
                        factory_reverse_pool: None,
                        token0_onchain: None,
                        token1_onchain: None,
                        config_check_label: "skipped_due_to_bytecode".to_string(),
                        config_check_ok: None,
                        status: st.to_string(),
                        error_or_limitation: Some(msg),
                    };
                    bump_counter(&mut total_counters, st);
                    bump_counter(
                        by_protocol
                            .entry(p.protocol.clone())
                            .or_insert_with(|| OutcomeCounters {
                                total_checks: 0,
                                verified: 0,
                                not_yet_deployed: 0,
                                invalid_bytecode: 0,
                                unexpected_bytecode: 0,
                                factory_mismatch: 0,
                                token_mismatch: 0,
                                config_mismatch: 0,
                                implementation_mismatch: 0,
                                rpc_lookup_failed: 0,
                                identity_incomplete: 0,
                            }),
                        st,
                    );
                    records.push(rec);
                    continue;
                }
            };

            let code_len = decoded.len();
            let raw_hash = format!("{:#x}", keccak256(&decoded));
            distinct_hashes_by_proto
                .entry(p.protocol.clone())
                .or_default()
                .insert(raw_hash.clone());

            let proxy_impl = detect_eip1167_proxy_impl(&decoded);
            let is_proxy = proxy_impl.is_some();

            // Verify EIP-1167 proxy implementation contract's own bytecode at blockHash (cached per window).
            let (impl_len_opt, impl_hash_opt, impl_verified_opt) = if let Some(im) = proxy_impl {
                let im_str = format!("{im:#x}");
                let key = (bhash_str.clone(), im_str.clone());
                let cached = if let Some(v) = proxy_impl_cache.get(&key) {
                    v.clone()
                } else {
                    let tag = serde_json::json!({ "blockHash": bhash_str });
                    let res: Result<String> = retry_rpc(max_retries, "mb5_impl_code", || async {
                        provider
                            .raw_request("eth_getCode".into(), serde_json::json!([im_str, tag]))
                            .await
                            .map_err(Into::into)
                    })
                    .await;
                    let val = match res {
                        Ok(hex_s) => match decode_runtime_bytecode(Ok(hex_s.as_str())) {
                            Ok(ib) => {
                                let ih = format!("{:#x}", keccak256(&ib));
                                proxy_impl_summaries.push(ProxyImplementationSummary {
                                    protocol: p.protocol.clone(),
                                    implementation_address: im_str.clone(),
                                    code_len_bytes: Some(ib.len()),
                                    code_hash: Some(ih.clone()),
                                    status: "VERIFIED_NONEMPTY_RUNTIME".to_string(),
                                });
                                (Some(ib.len()), Some(ih), true)
                            }
                            Err((st, _)) => {
                                proxy_impl_summaries.push(ProxyImplementationSummary {
                                    protocol: p.protocol.clone(),
                                    implementation_address: im_str.clone(),
                                    code_len_bytes: None,
                                    code_hash: None,
                                    status: st.to_string(),
                                });
                                (None, None, false)
                            }
                        },
                        Err(_) => {
                            proxy_impl_summaries.push(ProxyImplementationSummary {
                                protocol: p.protocol.clone(),
                                implementation_address: im_str.clone(),
                                code_len_bytes: None,
                                code_hash: None,
                                status: "RPC_LOOKUP_FAILED".to_string(),
                            });
                            (None, None, false)
                        }
                    };
                    proxy_impl_cache.insert(key, val.clone());
                    val
                };
                (cached.0, cached.1, Some(cached.2))
            } else {
                (None, None, None)
            };

            // On-chain factory(), token0(), token1().
            let common = ICommonPoolQuery5::new(p_addr, &provider);
            let fac_res = retry_rpc(max_retries, "mb5_pool_factory", || async {
                Ok(common.factory().block(bid).call().await?._0)
            })
            .await;
            let t0_res = retry_rpc(max_retries, "mb5_pool_t0", || async {
                Ok(common.token0().block(bid).call().await?._0)
            })
            .await;
            let t1_res = retry_rpc(max_retries, "mb5_pool_t1", || async {
                Ok(common.token1().block(bid).call().await?._0)
            })
            .await;

            // Reverse factory lookup.
            let rev_res: Result<Address> = match p.protocol.as_str() {
                "UniswapV2" => {
                    let fac = IUniV2FactoryQuery5::new(expected_fac, &provider);
                    retry_rpc(max_retries, "mb5_univ2_getpair", || async {
                        Ok(fac
                            .getPair(expected_t0, expected_t1)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                "UniswapV3" => {
                    let fac = IUniV3FactoryQuery5::new(expected_fac, &provider);
                    let fee_u24 = alloy::primitives::aliases::U24::try_from(
                        u32::try_from(p.fee_or_tick_spacing).unwrap_or(0),
                    )?;
                    retry_rpc(max_retries, "mb5_univ3_getpool", || async {
                        Ok(fac
                            .getPool(expected_t0, expected_t1, fee_u24)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                "AerodromeV2" => {
                    let fac = IAeroV2FactoryQuery5::new(expected_fac, &provider);
                    retry_rpc(max_retries, "mb5_aerov2_getpool", || async {
                        Ok(fac
                            .getPool(expected_t0, expected_t1, p.stable)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                "AerodromeCL" => {
                    let fac = IAeroCLFactoryQuery5::new(expected_fac, &provider);
                    let ts_i24 =
                        alloy::primitives::Signed::<24, 1>::try_from(p.fee_or_tick_spacing)?;
                    retry_rpc(max_retries, "mb5_aerocl_getpool", || async {
                        Ok(fac
                            .getPool(expected_t0, expected_t1, ts_i24)
                            .block(bid)
                            .call()
                            .await?
                            ._0)
                    })
                    .await
                }
                other => Err(anyhow::anyhow!("unknown protocol {other}")),
            };

            let (cfg_label, cfg_res): (&'static str, Result<bool>) = match p.protocol.as_str() {
                "UniswapV2" => ("univ2_static_30bps_immutable", Ok(true)),
                "UniswapV3" => {
                    let q = IUniV3FeeQuery5::new(p_addr, &provider);
                    let expected_fee = u32::try_from(p.fee_or_tick_spacing).unwrap_or(0);
                    let r = retry_rpc(max_retries, "mb5_univ3_fee", || async {
                        Ok(q.fee().block(bid).call().await?._0.to::<u32>())
                    })
                    .await
                    .map(|onchain| onchain == expected_fee);
                    ("univ3_fee_tier_eq_registry", r)
                }
                "AerodromeV2" => {
                    let q = IAeroV2PoolQuery5::new(p_addr, &provider);
                    let r = retry_rpc(max_retries, "mb5_aerov2_stable", || async {
                        Ok(q.stable().block(bid).call().await?._0)
                    })
                    .await
                    .map(|onchain| onchain == p.stable);
                    ("aerov2_stable_eq_registry", r)
                }
                "AerodromeCL" => {
                    let q = IAeroCLPoolQuery5::new(p_addr, &provider);
                    let r = retry_rpc(max_retries, "mb5_aerocl_ts", || async {
                        let ts = q.tickSpacing().block(bid).call().await?._0;
                        Ok(i32::try_from(ts).unwrap_or(i32::MIN))
                    })
                    .await
                    .map(|onchain| onchain == p.fee_or_tick_spacing);
                    ("aerocl_tick_spacing_eq_registry", r)
                }
                _ => ("unknown", Ok(false)),
            };

            if fac_res.is_err()
                || t0_res.is_err()
                || t1_res.is_err()
                || rev_res.is_err()
                || cfg_res.is_err()
            {
                let err_msg = format!(
                    "fac={:?} t0={:?} t1={:?} rev={:?} cfg={:?}",
                    fac_res.as_ref().err(),
                    t0_res.as_ref().err(),
                    t1_res.as_ref().err(),
                    rev_res.as_ref().err(),
                    cfg_res.as_ref().err(),
                );
                let st = "RPC_LOOKUP_FAILED";
                bump_counter(&mut total_counters, st);
                bump_counter(
                    by_protocol
                        .entry(p.protocol.clone())
                        .or_insert_with(|| OutcomeCounters {
                            total_checks: 0,
                            verified: 0,
                            not_yet_deployed: 0,
                            invalid_bytecode: 0,
                            unexpected_bytecode: 0,
                            factory_mismatch: 0,
                            token_mismatch: 0,
                            config_mismatch: 0,
                            implementation_mismatch: 0,
                            rpc_lookup_failed: 0,
                            identity_incomplete: 0,
                        }),
                    st,
                );
                records.push(PoolIdentityV5Record {
                    block_number: *bnum,
                    block_hash: bhash_str.clone(),
                    pool: p.pool.clone(),
                    protocol: p.protocol.clone(),
                    pair_label: p.pair_label.clone(),
                    runtime_code_hash: Some(raw_hash),
                    runtime_code_len_bytes: Some(code_len),
                    verification_method: "onchain_identity_query".to_string(),
                    masked_template_hash: None,
                    immutables_extracted_and_matched: None,
                    is_eip1167_minimal_proxy: is_proxy,
                    proxy_implementation: proxy_impl.map(|a| format!("{a:#x}")),
                    proxy_impl_code_len_bytes: impl_len_opt,
                    proxy_impl_code_hash: impl_hash_opt,
                    proxy_impl_verified: impl_verified_opt,
                    factory_expected: p.factory.clone(),
                    factory_onchain: fac_res.ok().map(|a| format!("{a:#x}")),
                    factory_reverse_pool: rev_res.ok().map(|a| format!("{a:#x}")),
                    token0_onchain: t0_res.ok().map(|a| format!("{a:#x}")),
                    token1_onchain: t1_res.ok().map(|a| format!("{a:#x}")),
                    config_check_label: cfg_label.to_string(),
                    config_check_ok: cfg_res.ok(),
                    status: st.to_string(),
                    error_or_limitation: Some(err_msg),
                });
                continue;
            }

            let fac_on = fac_res.unwrap();
            let t0_on = t0_res.unwrap();
            let t1_on = t1_res.unwrap();
            let rev_on = rev_res.unwrap();
            let cfg_ok = cfg_res.unwrap();
            let fac_match = fac_on == expected_fac;
            let rev_match = rev_on == p_addr;
            let tok_match = t0_on == expected_t0 && t1_on == expected_t1;

            let (method, masked_h, imm_ok, tpl_ok, extra_err) = match p.protocol.as_str() {
                "UniswapV3" => {
                    let fee_u32 = u32::try_from(p.fee_or_tick_spacing).unwrap_or(0);
                    let chk = verify_univ3_runtime_bytecode(
                        &decoded,
                        p_addr,
                        expected_fac,
                        expected_t0,
                        expected_t1,
                        fee_u32,
                    );
                    (
                        "univ3_masked_template_27_push32_immutables".to_string(),
                        Some(chk.masked_hash),
                        Some(chk.immutables_match),
                        chk.template_match,
                        chk.reason,
                    )
                }
                "UniswapV2" => {
                    let ok = dominant_univ2_hash.as_deref() == Some(raw_hash.as_str());
                    (
                        "univ2_exact_runtime_hash_no_immutables".to_string(),
                        None,
                        None,
                        ok,
                        if ok {
                            None
                        } else {
                            Some("UniswapV2 runtime hash != canonical cohort hash".to_string())
                        },
                    )
                }
                "AerodromeV2" | "AerodromeCL" => (
                    "eip1167_proxy_plus_impl_runtime_check".to_string(),
                    None,
                    None,
                    is_proxy,
                    if !is_proxy {
                        Some("expected EIP-1167 minimal proxy".to_string())
                    } else if impl_verified_opt == Some(false) {
                        Some("EIP-1167 implementation bytecode missing or failed".to_string())
                    } else {
                        None
                    },
                ),
                _ => ("unknown".to_string(), None, None, false, None),
            };

            let st = classify_v5_status(
                None,
                fac_match,
                rev_match,
                tok_match,
                cfg_ok,
                impl_verified_opt,
                tpl_ok,
                imm_ok.unwrap_or(true),
            );
            bump_counter(&mut total_counters, st);
            bump_counter(
                by_protocol
                    .entry(p.protocol.clone())
                    .or_insert_with(|| OutcomeCounters {
                        total_checks: 0,
                        verified: 0,
                        not_yet_deployed: 0,
                        invalid_bytecode: 0,
                        unexpected_bytecode: 0,
                        factory_mismatch: 0,
                        token_mismatch: 0,
                        config_mismatch: 0,
                        implementation_mismatch: 0,
                        rpc_lookup_failed: 0,
                        identity_incomplete: 0,
                    }),
                st,
            );
            records.push(PoolIdentityV5Record {
                block_number: *bnum,
                block_hash: bhash_str.clone(),
                pool: p.pool.clone(),
                protocol: p.protocol.clone(),
                pair_label: p.pair_label.clone(),
                runtime_code_hash: Some(raw_hash),
                runtime_code_len_bytes: Some(code_len),
                verification_method: method,
                masked_template_hash: masked_h,
                immutables_extracted_and_matched: imm_ok,
                is_eip1167_minimal_proxy: is_proxy,
                proxy_implementation: proxy_impl.map(|a| format!("{a:#x}")),
                proxy_impl_code_len_bytes: impl_len_opt,
                proxy_impl_code_hash: impl_hash_opt,
                proxy_impl_verified: impl_verified_opt,
                factory_expected: p.factory.clone(),
                factory_onchain: Some(format!("{fac_on:#x}")),
                factory_reverse_pool: Some(format!("{rev_on:#x}")),
                token0_onchain: Some(format!("{t0_on:#x}")),
                token1_onchain: Some(format!("{t1_on:#x}")),
                config_check_label: cfg_label.to_string(),
                config_check_ok: Some(cfg_ok),
                status: st.to_string(),
                error_or_limitation: extra_err,
            });
        }
    }

    let report = MultiBlockEvalV5Report {
        chain_id: BASE_CHAIN_ID,
        phase: "0.8.0.2.6.4".to_string(),
        registry_source: registry_path.display().to_string(),
        primary_rpc_redacted: redact_url(&primary_rpc),
        univ3_canonical_template_len_bytes: UNIV3_CANONICAL_RUNTIME_LEN,
        univ3_canonical_masked_template_hash: format!(
            "{:#x}",
            keccak256(UNIV3_CANONICAL_MASKED_TEMPLATE)
        ),
        univ3_immutable_slot_count: all_univ3_immutable_slots().len(),
        windows_evaluated: window_summaries,
        outcome_counters: total_counters,
        outcomes_by_protocol: by_protocol,
        proxy_implementations_checked: proxy_impl_summaries,
        distinct_runtime_code_hashes_by_protocol: distinct_hashes_by_proto
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
        preserved_v4_historical_evidence:
            "reports/phase_0_8_0_2_6_3_pool_identity_and_fee_parity.json: Aerodrome fee-to-quote parity 18/18 exact-wei (incl. 2 live dynamic-fee changes on 0xb2cc224c...: 169->247 and 169->278 pips); v3 48/48 second-provider quote agreement.".to_string(),
        limitations: vec![
            "Aerodrome fee-to-quote parity was NOT re-run in v5; v4 18/18 exact-wei parity is preserved as historical evidence.".to_string(),
            "EIP-1167 proxy implementation check verifies nonempty historical runtime bytecode and records keccak256 hash; it does not compare against an external audited source-build artifact.".to_string(),
            "No execution simulations or profitability claims; 30-day collection remains paused pending independent review.".to_string(),
        ],
        records,
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output_path, serde_json::to_string_pretty(&report)?)?;
    let c = &report.outcome_counters;
    println!(
        "Phase 0.8.0.2.6.4 complete: verified={}/{} unborn={} inv_bc={} unexp_bc={} fac_mis={} tok_mis={} cfg_mis={} impl_mis={} rpc_fail={} inc={}",
        c.verified,
        c.total_checks,
        c.not_yet_deployed,
        c.invalid_bytecode,
        c.unexpected_bytecode,
        c.factory_mismatch,
        c.token_mismatch,
        c.config_mismatch,
        c.implementation_mismatch,
        c.rpc_lookup_failed,
        c.identity_incomplete,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instantiate_univ3_fixture(
        pool: Address,
        factory: Address,
        token0: Address,
        token1: Address,
        fee: u32,
    ) -> Vec<u8> {
        let mut bc = UNIV3_CANONICAL_MASKED_TEMPLATE.to_vec();
        let ts = univ3_fee_to_tick_spacing(fee).unwrap();
        let max_liq = univ3_max_liquidity_per_tick(ts).unwrap();
        let write_addr = |buf: &mut [u8], slots: &[usize], a: Address| {
            let mut w = [0u8; 32];
            w[12..32].copy_from_slice(a.as_slice());
            for &s in slots {
                buf[s..s + 32].copy_from_slice(&w);
            }
        };
        let write_u32 = |buf: &mut [u8], slots: &[usize], v: u32| {
            let mut w = [0u8; 32];
            w[28..32].copy_from_slice(&v.to_be_bytes());
            for &s in slots {
                buf[s..s + 32].copy_from_slice(&w);
            }
        };
        let write_u128 = |buf: &mut [u8], slots: &[usize], v: u128| {
            let mut w = [0u8; 32];
            w[16..32].copy_from_slice(&v.to_be_bytes());
            for &s in slots {
                buf[s..s + 32].copy_from_slice(&w);
            }
        };
        write_addr(&mut bc, UNIV3_FACTORY_SLOTS, factory);
        write_addr(&mut bc, UNIV3_TOKEN0_SLOTS, token0);
        write_addr(&mut bc, UNIV3_TOKEN1_SLOTS, token1);
        write_addr(&mut bc, UNIV3_SELF_SLOTS, pool);
        write_u32(&mut bc, UNIV3_FEE_SLOTS, fee);
        write_u32(&mut bc, UNIV3_TICK_SPACING_SLOTS, ts as u32);
        write_u128(&mut bc, UNIV3_MAX_LIQ_SLOTS, max_liq);
        bc
    }

    #[test]
    fn test_real_univ3_template_two_different_immutables_pass() {
        let fac = Address::from_str("0x33128a8fc17869897dce68ed026d694621f6fdfd").unwrap();
        let weth = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let usdc = Address::from_str("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913").unwrap();
        let dai = Address::from_str("0x50c5725949a6f0c72e6c4a641f24049a917db0cb").unwrap();
        let p1 = Address::from_str("0xb4cb800910b228ed3d0834cf79d697127bbb00e5").unwrap();
        let p2 = Address::from_str("0xd0b53d9277642d899df5c87a3966a349a798f224").unwrap();

        let b1 = instantiate_univ3_fixture(p1, fac, weth, usdc, 100);
        let b2 = instantiate_univ3_fixture(p2, fac, weth, dai, 500);
        assert_ne!(keccak256(&b1), keccak256(&b2));

        let c1 = verify_univ3_runtime_bytecode(&b1, p1, fac, weth, usdc, 100);
        let c2 = verify_univ3_runtime_bytecode(&b2, p2, fac, weth, dai, 500);
        assert!(c1.template_match && c1.immutables_match);
        assert!(c2.template_match && c2.immutables_match);
        assert_eq!(c1.masked_hash, c2.masked_hash);
    }

    #[test]
    fn test_modified_executable_byte_and_wrong_immutable_fail() {
        let fac = Address::from_str("0x33128a8fc17869897dce68ed026d694621f6fdfd").unwrap();
        let weth = Address::from_str("0x4200000000000000000000000000000000000006").unwrap();
        let usdc = Address::from_str("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913").unwrap();
        let p1 = Address::from_str("0xb4cb800910b228ed3d0834cf79d697127bbb00e5").unwrap();

        // Flip 1 non-immutable executable byte.
        let mut tampered = instantiate_univ3_fixture(p1, fac, weth, usdc, 100);
        tampered[100] ^= 0xff;
        let chk_t = verify_univ3_runtime_bytecode(&tampered, p1, fac, weth, usdc, 100);
        assert!(!chk_t.template_match);

        // Wrong expected fee / immutable extraction mismatch.
        let valid = instantiate_univ3_fixture(p1, fac, weth, usdc, 100);
        let chk_fee = verify_univ3_runtime_bytecode(&valid, p1, fac, weth, usdc, 500);
        assert!(!chk_fee.immutables_match);

        // Wrong expected token.
        let bad_tok = Address::from_str("0x1111111111111111111111111111111111111111").unwrap();
        let chk_tok = verify_univ3_runtime_bytecode(&valid, p1, fac, bad_tok, usdc, 100);
        assert!(!chk_tok.immutables_match);
    }

    #[test]
    fn test_all_v5_failure_classifications_and_malformed_bytecode() {
        assert_eq!(
            classify_v5_status(None, true, true, true, true, Some(true), true, true),
            "VERIFIED"
        );
        assert_eq!(
            classify_v5_status(
                Some("RPC_LOOKUP_FAILED"),
                true,
                true,
                true,
                true,
                None,
                true,
                true
            ),
            "RPC_LOOKUP_FAILED"
        );
        assert_eq!(
            classify_v5_status(None, false, true, true, true, None, true, true),
            "FACTORY_MISMATCH"
        );
        assert_eq!(
            classify_v5_status(None, true, false, true, true, None, true, true),
            "FACTORY_MISMATCH"
        );
        assert_eq!(
            classify_v5_status(None, true, true, false, true, None, true, true),
            "TOKEN_MISMATCH"
        );
        assert_eq!(
            classify_v5_status(None, true, true, true, false, None, true, true),
            "CONFIG_MISMATCH"
        );
        assert_eq!(
            classify_v5_status(None, true, true, true, true, Some(false), true, true),
            "IMPLEMENTATION_MISMATCH"
        );
        assert_eq!(
            classify_v5_status(None, true, true, true, true, None, false, true),
            "UNEXPECTED_BYTECODE"
        );
        assert_eq!(
            classify_v5_status(None, true, true, true, true, None, true, false),
            "UNEXPECTED_BYTECODE"
        );
        assert_eq!(
            decode_runtime_bytecode(Ok("0x123")).unwrap_err().0,
            "INVALID_BYTECODE"
        );
        assert_eq!(
            decode_runtime_bytecode(Ok("0x")).unwrap_err().0,
            "NOT_YET_DEPLOYED"
        );
        assert_eq!(
            decode_runtime_bytecode(Err("timeout")).unwrap_err().0,
            "RPC_LOOKUP_FAILED"
        );
        assert!(univ3_max_liquidity_per_tick(0).is_err());
        assert!(univ3_fee_to_tick_spacing(123).is_err());
    }
}
