use alloy::eips::BlockId;
use alloy::primitives::{keccak256, Address, Bytes, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shared::calldata::encode_execute_arbitrage_multi;
use shared::types::{DexKind, SwapLegSpec};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-mainnet.public.blastapi.io";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const ANVIL_OWNER_ADDR: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

const UNI_V2_ROUTER: &str = "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24";
const UNI_V3_SWAP_ROUTER_02: &str = "0x2626664c2603336E57B271c5C0b26F421741e481";
const AERO_V2_ROUTER: &str = "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43";
const AERO_CL_ROUTER: &str = "0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5";

sol! {
    #[sol(rpc)]
    interface IBalancerVaultGd {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorGd {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    interface IFlashArbExecutorAdminGd {
        function setApprovedRouter(address _router, bool _approved) external;
    }

    interface IERC20Gd {
        function approve(address spender, uint256 value) external returns (bool);
        function balanceOf(address owner) external view returns (uint256);
    }

    interface IUniV2RouterGd {
        function swapExactTokensForTokensSupportingFeeOnTransferTokens(
            uint256 amountIn,
            uint256 amountOutMin,
            address[] calldata path,
            address to,
            uint256 deadline
        ) external;
    }

    struct AeroRouteGd {
        address from;
        address to;
        bool stable;
        address factory;
    }

    interface IAeroV2RouterGd {
        function swapExactTokensForTokens(
            uint256 amountIn,
            uint256 amountOutMin,
            AeroRouteGd[] calldata routes,
            address to,
            uint256 deadline
        ) external returns (uint256[] memory amounts);
    }

    struct UniV3ExactInputSingleParamsGd {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }

    interface IUniV3RouterGd {
        function exactInputSingle(UniV3ExactInputSingleParamsGd calldata params)
            external
            payable
            returns (uint256 amountOut);
    }

    struct AeroCLExactInputSingleParamsGd {
        address tokenIn;
        address tokenOut;
        int24 tickSpacing;
        address recipient;
        uint256 deadline;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }

    interface IAeroCLRouterGd {
        function exactInputSingle(AeroCLExactInputSingleParamsGd calldata params)
            external
            payable
            returns (uint256 amountOut);
    }
}

struct AnvilGuard(Child);
impl Drop for AnvilGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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
    decimals: u8,
    borrowable_from_balancer: bool,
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

#[derive(Debug, Clone, Serialize)]
struct SelectedDiagRoute {
    protocol_combo: String,
    pair_label: String,
    borrow_symbol: String,
    inter_symbol: String,
    leg1_pool: String,
    leg2_pool: String,
}

#[derive(Debug, Clone, Serialize)]
struct RouteDiagRecord {
    protocol_combo: String,
    pair_label: String,
    borrow_symbol: String,
    inter_symbol: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_raw: String,
    unmodified_revert_decoded: Option<String>,
    unmodified_revert_selector: Option<String>,
    unmodified_revert_raw_error: Option<String>,
    whale_imbalance_applied: bool,
    whale_imbalance_error: Option<String>,
    backrun_tx_status_success: Option<bool>,
    backrun_receipt_gas_used: Option<u64>,
    backrun_executor_balance_delta_borrow: Option<String>,
    backrun_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PercentileSummary {
    sample_count: usize,
    min: u64,
    p50: u64,
    max: u64,
}

#[derive(Debug, Clone, Serialize)]
struct GasDiagV2Report {
    chain_id: u64,
    phase: String,
    title: String,
    rpc_url_redacted: String,
    fork_block_number: u64,
    fork_block_hash: String,
    balancer_fees_collector: String,
    balancer_flash_fee_pct_e18: String,
    anvil_version: String,
    executor_compiler_version: String,
    executor_creation_bytecode_keccak256: String,
    routes_tested: usize,
    successful_backrun_full_path_count: usize,
    unmodified_revert_reasons_decoded: BTreeMap<String, usize>,
    successful_gas_by_protocol_combo: BTreeMap<String, PercentileSummary>,
    successful_gas_by_pair: BTreeMap<String, PercentileSummary>,
    limitations: Vec<String>,
    records: Vec<RouteDiagRecord>,
    safety_state: SafetyState,
}

#[derive(Debug, Clone, Serialize)]
struct SafetyState {
    dry_run: bool,
    research_mode: bool,
    deployed_capital_inr: u64,
    live_broadcasting: bool,
}

fn swap_router_for_protocol(s: &str) -> Result<Address> {
    let addr = match s {
        "UniswapV2" => UNI_V2_ROUTER,
        "UniswapV3" => UNI_V3_SWAP_ROUTER_02,
        "AerodromeV2" => AERO_V2_ROUTER,
        "AerodromeCL" => AERO_CL_ROUTER,
        other => anyhow::bail!("Unsupported protocol {other}"),
    };
    Ok(Address::from_str(addr)?)
}

fn to_dex_kind(s: &str) -> Result<DexKind> {
    match s {
        "UniswapV2" => Ok(DexKind::UniswapV2),
        "UniswapV3" => Ok(DexKind::UniswapV3),
        "AerodromeV2" => Ok(DexKind::AerodromeV2),
        "AerodromeCL" => Ok(DexKind::AerodromeCL),
        other => anyhow::bail!("Unsupported protocol {other}"),
    }
}

/// Decodes standard Solidity `Error(string)` (selector `0x08c379a0`) or returns raw selector.
fn decode_revert_hex(raw_hex: &str) -> (Option<String>, Option<String>) {
    let Some(body) = raw_hex.strip_prefix("0x") else {
        return (None, None);
    };
    if body.len() < 8 {
        return (None, None);
    }
    let selector = format!("0x{}", &body[..8]);
    if selector == "0x08c379a0" && body.len() >= 8 + 128 {
        if let Ok(data) = alloy::hex::decode(&body[8..]) {
            if let Ok(msg) = String::abi_decode(&data, false) {
                return (Some(selector), Some(msg));
            }
        }
    }
    (Some(selector), None)
}

fn extract_revert_from_err(err_str: &str) -> (Option<String>, Option<String>) {
    if let Some(pos) = err_str.find("0x08c379a0") {
        let hex_part: String = err_str[pos..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == 'x')
            .collect();
        return decode_revert_hex(&hex_part);
    }
    if let Some(pos) = err_str.find("execution reverted: ") {
        let msg = err_str[pos + 20..]
            .split('"')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        return (None, Some(msg));
    }
    (None, None)
}

fn loan_for_symbol(sym: &str, dec: u8) -> u128 {
    match sym {
        "WETH" => 5_000_000_000_000_000,     // 0.005 WETH
        "USDC" | "USDbC" => 10_000_000,      // 10 USD
        "DAI" => 10_000_000_000_000_000_000, // 10 DAI
        "cbBTC" => 20_000,                   // 0.0002 cbBTC
        _ => 10u128.saturating_pow(dec as u32) / 100,
    }
}

fn whale_inter_amount_for_symbol(sym: &str, dec: u8) -> u128 {
    // Large enough inside the ephemeral local fork to push Leg 1 price clearly into profitable
    // backrun territory, using Balancer Vault's existing balances.
    match sym {
        "WETH" => 15_000_000_000_000_000_000,            // 15 WETH
        "USDC" | "USDbC" => 50_000_000_000,              // 50,000 USD
        "DAI" => 50_000_000_000_000_000_000_000,         // 50,000 DAI
        "cbBTC" => 50_000_000,                           // 0.5 cbBTC
        "AERO" => 20_000_000_000_000_000_000_000,        // 20,000 AERO
        "cbETH" | "wstETH" => 5_000_000_000_000_000_000, // 5 LST
        _ => 10u128.saturating_pow(dec as u32) * 100,
    }
}

fn summarize_gas(mut vals: Vec<u64>) -> Option<PercentileSummary> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable();
    let n = vals.len();
    let idx = (n * 50).div_ceil(100).saturating_sub(1).min(n - 1);
    Some(PercentileSummary {
        sample_count: n,
        min: vals[0],
        p50: vals[idx],
        max: vals[n - 1],
    })
}

fn select_liquid_routes_per_combo(
    pools: &[RegistryPool],
    borrowable: &BTreeSet<String>,
) -> Vec<SelectedDiagRoute> {
    // Prefer deep liquid pairs (USDC/WETH, WETH/cbBTC, DAI/USDC, USDC/USDbC, DAI/WETH, USDbC/WETH)
    // so whale swaps inside the ephemeral fork cleanly produce valid profitable backruns.
    let pair_priority = |pair: &str| -> usize {
        match pair {
            "USDC/WETH" => 0,
            "WETH/cbBTC" => 1,
            "DAI/USDC" => 2,
            "USDC/USDbC" => 3,
            "DAI/WETH" => 4,
            "USDbC/WETH" => 5,
            "USDC/cbBTC" => 6,
            "WETH/cbETH" => 7,
            "WETH/wstETH" => 8,
            _ => 9,
        }
    };
    let mut by_pair: BTreeMap<String, Vec<&RegistryPool>> = BTreeMap::new();
    for p in pools {
        by_pair.entry(p.pair_label.clone()).or_default().push(p);
    }
    let mut by_combo: BTreeMap<String, Vec<SelectedDiagRoute>> = BTreeMap::new();
    for plist in by_pair.values() {
        for p1 in plist {
            for p2 in plist {
                if p1.pool == p2.pool {
                    continue;
                }
                let combo = format!("{}->{}", p1.protocol, p2.protocol);
                for (b, i) in [
                    (&p1.token0_symbol, &p1.token1_symbol),
                    (&p1.token1_symbol, &p1.token0_symbol),
                ] {
                    if borrowable.contains(b) {
                        by_combo
                            .entry(combo.clone())
                            .or_default()
                            .push(SelectedDiagRoute {
                                protocol_combo: combo.clone(),
                                pair_label: p1.pair_label.clone(),
                                borrow_symbol: b.clone(),
                                inter_symbol: i.clone(),
                                leg1_pool: p1.pool.clone(),
                                leg2_pool: p2.pool.clone(),
                            });
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    for (_combo, mut routes) in by_combo {
        routes.sort_by_key(|r| (pair_priority(&r.pair_label), r.borrow_symbol != "WETH"));
        if let Some(first) = routes.first() {
            out.push(first.clone());
        }
    }
    out
}

fn find_free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn redact_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        format!("{scheme}://{}", rest.split('/').next().unwrap_or(""))
    } else {
        url.to_string()
    }
}

fn parse_hex_u64(v: Option<&serde_json::Value>) -> Option<u64> {
    v.and_then(|x| x.as_str())
        .and_then(|s| s.strip_prefix("0x"))
        .and_then(|h| u64::from_str_radix(h, 16).ok())
}

async fn wait_for_anvil(anvil_url: &str) -> Result<()> {
    let p = ProviderBuilder::new().on_http(anvil_url.parse()?);
    for _ in 0..80 {
        if p.get_block_number().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    anyhow::bail!("Timed out waiting for Anvil")
}

async fn send_and_wait_rcpt<P, T>(anvil: &P, tx_obj: serde_json::Value) -> Result<serde_json::Value>
where
    P: Provider<T>,
    T: alloy::transports::Transport + Clone,
{
    let th: String = anvil
        .raw_request("eth_sendTransaction".into(), (tx_obj,))
        .await?;
    for _ in 0..60 {
        if let Ok(r) = anvil
            .raw_request::<_, serde_json::Value>("eth_getTransactionReceipt".into(), (th.clone(),))
            .await
        {
            if !r.is_null() {
                return Ok(r);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    anyhow::bail!("receipt timeout for {th}")
}

fn parse_args() -> Result<(String, PathBuf, PathBuf, PathBuf, PathBuf)> {
    let mut rpc_url = DEFAULT_RPC_URL.to_string();
    let mut registry =
        PathBuf::from("reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json");
    let mut output =
        PathBuf::from("reports/phase_0_8_0_2_8_1_revert_and_successful_gas_calibration.json");
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
    let mut anvil_bin = PathBuf::from(&home)
        .join(".foundry")
        .join("bin")
        .join("anvil.exe");
    let mut artifact = PathBuf::from(&home)
        .join(".cryp_contracts_build")
        .join("out")
        .join("FlashArbExecutor.sol")
        .join("FlashArbExecutor.json");
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc-url" => {
                i += 1;
                rpc_url = args.get(i).context("--rpc-url")?.clone();
            }
            "--registry" => {
                i += 1;
                registry = PathBuf::from(args.get(i).context("--registry")?);
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).context("--output")?);
            }
            "--anvil" => {
                i += 1;
                anvil_bin = PathBuf::from(args.get(i).context("--anvil")?);
            }
            "--artifact" => {
                i += 1;
                artifact = PathBuf::from(args.get(i).context("--artifact")?);
            }
            other => anyhow::bail!("Unknown arg: {other}"),
        }
        i += 1;
    }
    Ok((rpc_url, registry, output, anvil_bin, artifact))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (rpc_url, registry_path, output_path, anvil_bin, artifact_path) = parse_args()?;
    let reg: RegistryReport = serde_json::from_str(&std::fs::read_to_string(&registry_path)?)?;
    let art_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&artifact_path)?)?;
    let bc_hex = art_json["bytecode"]["object"]
        .as_str()
        .context("Missing bytecode.object")?
        .strip_prefix("0x")
        .context("Missing 0x")?;
    let creation_bytecode = Bytes::from(alloy::hex::decode(bc_hex)?);
    let exec_bc_hash = format!("{:#x}", keccak256(&creation_bytecode));
    let exec_solc_ver = art_json["metadata"]["compiler"]["version"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();
    let anvil_ver = Command::new(&anvil_bin)
        .arg("--version")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let primary = ProviderBuilder::new().on_http(rpc_url.parse()?);
    let fork_block = reg.snapshot_block;
    let blk_json: serde_json::Value = primary
        .raw_request(
            "eth_getBlockByNumber".into(),
            serde_json::json!([format!("0x{fork_block:x}"), false]),
        )
        .await?;
    let fork_hash_str = blk_json["hash"]
        .as_str()
        .context("missing block hash")?
        .to_string();
    let fork_hash = B256::from_str(&fork_hash_str)?;
    let bid = BlockId::Hash(fork_hash.into());

    let vault_addr = Address::from_str(BALANCER_V2_VAULT)?;
    let vault = IBalancerVaultGd::new(vault_addr, &primary);
    let collector_addr = vault.getProtocolFeesCollector().block(bid).call().await?._0;
    let bal_pct = IProtocolFeesCollectorGd::new(collector_addr, &primary)
        .getFlashLoanFeePercentage()
        .block(bid)
        .call()
        .await?
        ._0;

    let mut token_addrs: HashMap<String, Address> = HashMap::new();
    let mut token_decs: HashMap<String, u8> = HashMap::new();
    let mut borrowable: BTreeSet<String> = BTreeSet::new();
    for t in &reg.tokens {
        if t.symbol_lookup_status == "OK" && t.symbol_matches_expected == Some(true) {
            token_addrs.insert(t.expected_symbol.clone(), Address::from_str(&t.address)?);
            token_decs.insert(t.expected_symbol.clone(), t.decimals);
            if t.borrowable_from_balancer {
                borrowable.insert(t.expected_symbol.clone());
            }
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
    let pool_map: HashMap<String, &RegistryPool> =
        eligible_pools.iter().map(|p| (p.pool.clone(), p)).collect();
    let selected = select_liquid_routes_per_combo(&eligible_pools, &borrowable);

    let port = find_free_port()?;
    let anvil_url = format!("http://127.0.0.1:{port}");
    let child = Command::new(&anvil_bin)
        .args([
            "--fork-url",
            &rpc_url,
            "--fork-block-number",
            &fork_block.to_string(),
            "--chain-id",
            &BASE_CHAIN_ID.to_string(),
            "--port",
            &port.to_string(),
            "--silent",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let _guard = AnvilGuard(child);
    wait_for_anvil(&anvil_url).await?;

    let anvil = ProviderBuilder::new().on_http(anvil_url.parse()?);
    let owner = Address::from_str(ANVIL_OWNER_ADDR)?;

    // Deploy unmodified FlashArbExecutor and approve all 4 canonical swap routers.
    let args_enc = (vault_addr, owner, U256::ZERO).abi_encode_params();
    let mut deploy_data = Vec::with_capacity(creation_bytecode.len() + args_enc.len());
    deploy_data.extend_from_slice(&creation_bytecode);
    deploy_data.extend_from_slice(&args_enc);
    let d_rcpt = send_and_wait_rcpt(
        &anvil,
        serde_json::json!({
            "from": format!("{owner:?}"),
            "data": format!("0x{}", alloy::hex::encode(&deploy_data)),
            "gas": "0x500000",
        }),
    )
    .await?;
    let exec_addr = Address::from_str(
        d_rcpt["contractAddress"]
            .as_str()
            .context("no contractAddress")?,
    )?;
    for proto in ["UniswapV2", "UniswapV3", "AerodromeV2", "AerodromeCL"] {
        let r = swap_router_for_protocol(proto)?;
        let cd = IFlashArbExecutorAdminGd::setApprovedRouterCall {
            _router: r,
            _approved: true,
        }
        .abi_encode();
        let _ = send_and_wait_rcpt(
            &anvil,
            serde_json::json!({
                "from": format!("{owner:?}"),
                "to": format!("{exec_addr:?}"),
                "data": format!("0x{}", alloy::hex::encode(&cd)),
                "gas": "0x30000",
            }),
        )
        .await?;
    }

    let _: () = anvil
        .raw_request(
            "anvil_impersonateAccount".into(),
            (format!("{vault_addr:?}"),),
        )
        .await?;
    let _: () = anvil
        .raw_request(
            "anvil_setBalance".into(),
            (format!("{vault_addr:?}"), "0x56bc75e2d63100000"),
        )
        .await?;

    let mut records = Vec::new();
    let mut rev_reason_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut ok_gas_by_combo: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut ok_gas_by_pair: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut ok_count = 0usize;

    for rt in &selected {
        let p1 = pool_map[&rt.leg1_pool];
        let p2 = pool_map[&rt.leg2_pool];
        let b_addr = token_addrs[&rt.borrow_symbol];
        let i_addr = token_addrs[&rt.inter_symbol];
        let b_dec = token_decs[&rt.borrow_symbol];
        let i_dec = token_decs[&rt.inter_symbol];
        let loan = loan_for_symbol(&rt.borrow_symbol, b_dec);
        let r1 = swap_router_for_protocol(&p1.protocol)?;
        let r2 = swap_router_for_protocol(&p2.protocol)?;
        let s1 = SwapLegSpec {
            kind: to_dex_kind(&p1.protocol)?,
            router: r1,
            factory: Address::from_str(&p1.factory)?,
            fee_or_tick_spacing: p1.fee_or_tick_spacing,
            stable: p1.stable,
        };
        let s2 = SwapLegSpec {
            kind: to_dex_kind(&p2.protocol)?,
            router: r2,
            factory: Address::from_str(&p2.factory)?,
            fee_or_tick_spacing: p2.fee_or_tick_spacing,
            stable: p2.stable,
        };
        let calldata =
            encode_execute_arbitrage_multi(b_addr, loan, s1, s2, i_addr, U256::from(1u8))?;
        let tx_obj = serde_json::json!({
            "from": format!("{owner:?}"),
            "to": format!("{exec_addr:?}"),
            "data": format!("0x{}", alloy::hex::encode(&calldata)),
            "gas": "0x2dc6c0", // 3,000,000
        });

        // 1. Decode exact revert reason on unmodified historical fork state via eth_call.
        let (rev_sel, rev_dec, rev_raw) = match anvil
            .raw_request::<_, String>("eth_call".into(), (tx_obj.clone(), "latest"))
            .await
        {
            Ok(_) => (
                None,
                Some("UNEXPECTED_SUCCESS_UNMODIFIED".to_string()),
                None,
            ),
            Err(e) => {
                let s = e.to_string();
                let (sel, dec) = extract_revert_from_err(&s);
                (sel, dec, Some(s))
            }
        };
        if let Some(ref d) = rev_dec {
            *rev_reason_counts.entry(d.clone()).or_default() += 1;
        } else if let Some(ref sel) = rev_sel {
            *rev_reason_counts.entry(sel.clone()).or_default() += 1;
        } else {
            *rev_reason_counts
                .entry("UNKNOWN_REVERT".to_string())
                .or_default() += 1;
        }

        // 2. Ephemeral snapshot -> impersonated Vault whale swap (inter -> borrow on leg1)
        //    -> execute UNMODIFIED FlashArbExecutor (balance=0, minOnChainProfit=1).
        let snap_id: String = anvil.raw_request("evm_snapshot".into(), ()).await?;
        let whale_amt = U256::from(whale_inter_amount_for_symbol(&rt.inter_symbol, i_dec));
        let approve_cd = IERC20Gd::approveCall {
            spender: r1,
            value: whale_amt,
        }
        .abi_encode();
        let whale_swap_cd: Vec<u8> = match p1.protocol.as_str() {
            "UniswapV2" => {
                IUniV2RouterGd::swapExactTokensForTokensSupportingFeeOnTransferTokensCall {
                    amountIn: whale_amt,
                    amountOutMin: U256::ZERO,
                    path: vec![i_addr, b_addr],
                    to: vault_addr,
                    deadline: U256::from(u64::MAX),
                }
                .abi_encode()
            }
            "AerodromeV2" => IAeroV2RouterGd::swapExactTokensForTokensCall {
                amountIn: whale_amt,
                amountOutMin: U256::ZERO,
                routes: vec![AeroRouteGd {
                    from: i_addr,
                    to: b_addr,
                    stable: p1.stable,
                    factory: Address::from_str(&p1.factory)?,
                }],
                to: vault_addr,
                deadline: U256::from(u64::MAX),
            }
            .abi_encode(),
            "UniswapV3" => {
                let fee_u24 = alloy::primitives::aliases::U24::try_from(
                    u32::try_from(p1.fee_or_tick_spacing).unwrap_or(0),
                )?;
                IUniV3RouterGd::exactInputSingleCall {
                    params: UniV3ExactInputSingleParamsGd {
                        tokenIn: i_addr,
                        tokenOut: b_addr,
                        fee: fee_u24,
                        recipient: vault_addr,
                        amountIn: whale_amt,
                        amountOutMinimum: U256::ZERO,
                        sqrtPriceLimitX96: alloy::primitives::Uint::<160, 3>::ZERO,
                    },
                }
                .abi_encode()
            }
            "AerodromeCL" => {
                let ts_i24 = alloy::primitives::Signed::<24, 1>::try_from(p1.fee_or_tick_spacing)?;
                IAeroCLRouterGd::exactInputSingleCall {
                    params: AeroCLExactInputSingleParamsGd {
                        tokenIn: i_addr,
                        tokenOut: b_addr,
                        tickSpacing: ts_i24,
                        recipient: vault_addr,
                        deadline: U256::from(u64::MAX),
                        amountIn: whale_amt,
                        amountOutMinimum: U256::ZERO,
                        sqrtPriceLimitX96: alloy::primitives::Uint::<160, 3>::ZERO,
                    },
                }
                .abi_encode()
            }
            _ => unreachable!(),
        };

        let whale_res = async {
            let _ = send_and_wait_rcpt(
                &anvil,
                serde_json::json!({
                    "from": format!("{vault_addr:?}"),
                    "to": format!("{i_addr:?}"),
                    "data": format!("0x{}", alloy::hex::encode(&approve_cd)),
                    "gas": "0x30000",
                }),
            )
            .await?;
            let sr = send_and_wait_rcpt(
                &anvil,
                serde_json::json!({
                    "from": format!("{vault_addr:?}"),
                    "to": format!("{r1:?}"),
                    "data": format!("0x{}", alloy::hex::encode(&whale_swap_cd)),
                    "gas": "0x2dc6c0",
                }),
            )
            .await?;
            let ok = sr.get("status").and_then(|v| v.as_str()) == Some("0x1");
            if !ok {
                anyhow::bail!("whale swap reverted (status=0x0)");
            }
            Ok::<(), anyhow::Error>(())
        }
        .await;

        let (whale_ok, whale_err, backrun_ok, backrun_gas, bal_delta, backrun_err) = match whale_res
        {
            Err(e) => (false, Some(e.to_string()), None, None, None, None),
            Ok(()) => {
                let bal_cd = IERC20Gd::balanceOfCall { owner: exec_addr }.abi_encode();
                let b_before: Option<u128> = anvil
                    .raw_request::<_, String>(
                        "eth_call".into(),
                        (
                            serde_json::json!({
                                "to": format!("{b_addr:?}"),
                                "data": format!("0x{}", alloy::hex::encode(&bal_cd)),
                            }),
                            "latest",
                        ),
                    )
                    .await
                    .ok()
                    .and_then(|s| {
                        s.strip_prefix("0x")
                            .and_then(|h| u128::from_str_radix(h, 16).ok())
                    });

                match send_and_wait_rcpt(&anvil, tx_obj).await {
                    Ok(rcpt) => {
                        let ok = rcpt
                            .get("status")
                            .and_then(|v| v.as_str())
                            .map(|s| s == "0x1");
                        let gu = parse_hex_u64(rcpt.get("gasUsed"));
                        let b_after: Option<u128> = anvil
                            .raw_request::<_, String>(
                                "eth_call".into(),
                                (
                                    serde_json::json!({
                                        "to": format!("{b_addr:?}"),
                                        "data": format!("0x{}", alloy::hex::encode(&bal_cd)),
                                    }),
                                    "latest",
                                ),
                            )
                            .await
                            .ok()
                            .and_then(|s| {
                                s.strip_prefix("0x")
                                    .and_then(|h| u128::from_str_radix(h, 16).ok())
                            });
                        let delta = match (b_before, b_after) {
                            (Some(bb), Some(ba)) => Some(((ba as i128) - (bb as i128)).to_string()),
                            _ => None,
                        };
                        let err = if ok == Some(false) {
                            Some("backrun reverted (status=0x0)".to_string())
                        } else {
                            None
                        };
                        (true, None, ok, gu, delta, err)
                    }
                    Err(e) => (true, None, Some(false), None, None, Some(e.to_string())),
                }
            }
        };

        let _: bool = anvil.raw_request("evm_revert".into(), (snap_id,)).await?;

        if backrun_ok == Some(true) {
            ok_count += 1;
            if let Some(gu) = backrun_gas {
                ok_gas_by_combo
                    .entry(rt.protocol_combo.clone())
                    .or_default()
                    .push(gu);
                ok_gas_by_pair
                    .entry(rt.pair_label.clone())
                    .or_default()
                    .push(gu);
            }
        }

        records.push(RouteDiagRecord {
            protocol_combo: rt.protocol_combo.clone(),
            pair_label: rt.pair_label.clone(),
            borrow_symbol: rt.borrow_symbol.clone(),
            inter_symbol: rt.inter_symbol.clone(),
            leg1_pool: rt.leg1_pool.clone(),
            leg2_pool: rt.leg2_pool.clone(),
            loan_amount_raw: loan.to_string(),
            unmodified_revert_decoded: rev_dec,
            unmodified_revert_selector: rev_sel,
            unmodified_revert_raw_error: rev_raw,
            whale_imbalance_applied: whale_ok,
            whale_imbalance_error: whale_err,
            backrun_tx_status_success: backrun_ok,
            backrun_receipt_gas_used: backrun_gas,
            backrun_executor_balance_delta_borrow: bal_delta,
            backrun_error: backrun_err,
        });
    }

    let report = GasDiagV2Report {
        chain_id: BASE_CHAIN_ID,
        phase: "0.8.0.2.8.1".to_string(),
        title: "Revert Diagnosis & Valid Successful-Path Full Execution Gas Calibration".to_string(),
        rpc_url_redacted: redact_url(&rpc_url),
        fork_block_number: fork_block,
        fork_block_hash: fork_hash_str,
        balancer_fees_collector: format!("{collector_addr:#x}"),
        balancer_flash_fee_pct_e18: bal_pct.to_string(),
        anvil_version: anvil_ver,
        executor_compiler_version: exec_solc_ver,
        executor_creation_bytecode_keccak256: exec_bc_hash,
        routes_tested: records.len(),
        successful_backrun_full_path_count: ok_count,
        unmodified_revert_reasons_decoded: rev_reason_counts,
        successful_gas_by_protocol_combo: ok_gas_by_combo
            .into_iter()
            .filter_map(|(k, v)| summarize_gas(v).map(|s| (k, s)))
            .collect(),
        successful_gas_by_pair: ok_gas_by_pair
            .into_iter()
            .filter_map(|(k, v)| summarize_gas(v).map(|s| (k, s)))
            .collect(),
        limitations: vec![
            "Successful backrun gas uses an ephemeral whale-imbalanced Leg 1 inside a local Anvil fork (executor balance=0, unmodified FlashArbExecutor.sol, minOnChainProfit=1).".to_string(),
            "Backrun success establishes true full-path execution gas, NOT that real Base Mainnet blocks contain profitable opportunities.".to_string(),
            "Single snapshot block (75919691) and 1 liquid route per protocol combination.".to_string(),
        ],
        records,
        safety_state: SafetyState {
            dry_run: true,
            research_mode: true,
            deployed_capital_inr: 0,
            live_broadcasting: false,
        },
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output_path, serde_json::to_string_pretty(&report)?)?;
    println!(
        "Phase 0.8.0.2.8.1 complete: routes={} successful_full_path={}/{} balancer_fee={}",
        report.routes_tested,
        report.successful_backrun_full_path_count,
        report.routes_tested,
        report.balancer_flash_fee_pct_e18,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_revert_extracts_selector_and_message() {
        let (sel, msg) = extract_revert_from_err(
            "server returned an error: execution reverted: Insufficient profit\"",
        );
        assert_eq!(sel, None);
        assert_eq!(msg.as_deref(), Some("Insufficient profit"));

        let s = summarize_gas(vec![500_000, 350_000, 400_000]).unwrap();
        assert_eq!(s.min, 350_000);
        assert_eq!(s.p50, 400_000);
        assert_eq!(s.max, 500_000);
    }
}
