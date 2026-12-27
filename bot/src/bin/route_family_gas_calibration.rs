use alloy::consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Encodable2718;
use alloy::eips::BlockId;
use alloy::network::TxSignerSync;
use alloy::primitives::{keccak256, Address, Bytes, TxKind, B256, U256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::{SolCall, SolValue};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use shared::calldata::encode_execute_arbitrage_multi;
use shared::tx_cost::{IGasPriceOracleCost, BASE_GAS_PRICE_ORACLE_ADDRESS};
use shared::types::{DexKind, SwapLegSpec};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::str::FromStr;

const BASE_CHAIN_ID: u64 = 8453;
const DEFAULT_RPC_URL: &str = "https://base-mainnet.public.blastapi.io";
const BALANCER_V2_VAULT: &str = "0xBA12222222228d8Ba445958a75a0704d566BF2C8";
const ANVIL_THROW_AWAY_KEY: &str =
    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_OWNER_ADDR: &str = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";
const UNI_V2_ROUTER: &str = "0x4752ba5DBc23f44D87826276BF6Fd6b1C372aD24";
const UNI_V3_SWAP_ROUTER_02: &str = "0x2626664c2603336E57B271c5C0b26F421741e481";
const AERO_V2_ROUTER: &str = "0xcF77a3Ba9A5CA399B7c97c74d54e5b1Beb874E43";
const AERO_CL_ROUTER: &str = "0xBE6D8f0d05cC4be24d5167a3eF062215bE6D18a5";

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

sol! {
    #[sol(rpc)]
    interface IBalancerVaultGc {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    interface IProtocolFeesCollectorGc {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }

    interface IFlashArbExecutorAdminGc {
        function setApprovedRouter(address _router, bool _approved) external;
    }

    interface IERC20TransferGc {
        function transfer(address to, uint256 value) external returns (bool);
        function balanceOf(address owner) external view returns (uint256);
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
    router_or_quoter: String,
    fee_or_tick_spacing: i32,
    stable: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SelectedCalibRoute {
    protocol_combo: String,
    pair_label: String,
    borrow_symbol: String,
    inter_symbol: String,
    leg1_pool: String,
    leg1_protocol: String,
    leg2_pool: String,
    leg2_protocol: String,
}

#[derive(Debug, Clone, Serialize)]
struct GasMeasurementRecord {
    protocol_combo: String,
    pair_label: String,
    borrow_symbol: String,
    inter_symbol: String,
    leg1_pool: String,
    leg2_pool: String,
    loan_amount_raw: String,
    size_tier: String,
    mode: String, // "diagnostic_full_path_seeded" | "production_revert_unseeded"
    calldata_hex: String,
    calldata_len_bytes: usize,
    eth_estimate_gas: Option<u64>,
    tx_status_success: Option<bool>,
    receipt_gas_used: Option<u64>,
    revert_reason: Option<String>,
    l1_fee_eth_wei: Option<String>,
    l2_fee_at_base_fee_eth_wei: Option<String>,
    flash_fee_borrow_unit: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct PercentileSummary {
    sample_count: usize,
    min: u64,
    p50: u64,
    p95: Option<u64>,
    max: u64,
}

#[derive(Debug, Clone, Serialize)]
struct GasCalibrationReport {
    chain_id: u64,
    phase: String,
    title: String,
    rpc_url_redacted: String,
    fork_block_number: u64,
    fork_block_hash: String,
    base_fee_per_gas_wei: Option<u128>,
    balancer_flash_fee_pct_e18: Option<String>,
    anvil_version: String,
    executor_compiler_version: String,
    executor_creation_bytecode_len_bytes: usize,
    executor_creation_bytecode_keccak256: String,
    routes_selected_count: usize,
    diagnostic_attempts: usize,
    diagnostic_succeeded: usize,
    revert_attempts: usize,
    revert_confirmed: usize,
    diagnostic_gas_by_protocol_combo: BTreeMap<String, PercentileSummary>,
    diagnostic_gas_by_pair: BTreeMap<String, PercentileSummary>,
    diagnostic_gas_by_borrow_symbol: BTreeMap<String, PercentileSummary>,
    revert_gas_by_protocol_combo: BTreeMap<String, PercentileSummary>,
    limitations: Vec<String>,
    measurements: Vec<GasMeasurementRecord>,
    safety_state: SafetyState,
}

#[derive(Debug, Clone, Serialize)]
struct SafetyState {
    dry_run: bool,
    research_mode: bool,
    deployed_capital_inr: u64,
    live_broadcasting: bool,
}

fn nearest_rank_percentile(sorted: &[u64], pct: usize) -> Option<u64> {
    if sorted.is_empty() || pct == 0 || pct > 100 {
        return None;
    }
    let rank = (sorted.len() * pct).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[idx])
}

fn summarize_gas_samples(mut vals: Vec<u64>) -> Option<PercentileSummary> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable();
    let n = vals.len();
    Some(PercentileSummary {
        sample_count: n,
        min: vals[0],
        p50: nearest_rank_percentile(&vals, 50)?,
        p95: if n >= 5 {
            nearest_rank_percentile(&vals, 95)
        } else {
            None
        },
        max: vals[n - 1],
    })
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

fn loan_sizes_for_symbol(sym: &str, decimals: u8) -> Result<[(String, u128); 2]> {
    let pair = match sym {
        "WETH" => (1_000_000_000_000_000u128, 5_000_000_000_000_000u128), // 0.001 / 0.005 WETH
        "USDC" | "USDbC" => (5_000_000u128, 25_000_000u128),              // 5 / 25 USD
        "DAI" => (
            5_000_000_000_000_000_000u128,
            25_000_000_000_000_000_000u128,
        ), // 5 / 25 DAI
        "cbBTC" => (10_000u128, 50_000u128),                              // 0.0001 / 0.0005 cbBTC
        _ => {
            let unit = 10u128
                .checked_pow(decimals as u32)
                .context("decimals overflow")?;
            (unit / 100, unit / 20)
        }
    };
    Ok([("small".to_string(), pair.0), ("5x".to_string(), pair.1)])
}

/// Selects 1 route per distinct protocol combination present in the registry, rotating across
/// pairs and borrowable symbols so non-WETH/USDC pairs and unmeasured protocols are covered.
fn select_calibration_routes(
    pools: &[RegistryPool],
    borrowable: &BTreeSet<String>,
) -> Vec<SelectedCalibRoute> {
    let mut by_pair: BTreeMap<String, Vec<&RegistryPool>> = BTreeMap::new();
    for p in pools {
        by_pair.entry(p.pair_label.clone()).or_default().push(p);
    }

    let mut by_combo: BTreeMap<String, Vec<SelectedCalibRoute>> = BTreeMap::new();
    for plist in by_pair.values() {
        for p1 in plist {
            for p2 in plist {
                if p1.pool == p2.pool {
                    continue;
                }
                let combo = format!("{}->{}", p1.protocol, p2.protocol);
                if borrowable.contains(&p1.token0_symbol) {
                    by_combo
                        .entry(combo.clone())
                        .or_default()
                        .push(SelectedCalibRoute {
                            protocol_combo: combo.clone(),
                            pair_label: p1.pair_label.clone(),
                            borrow_symbol: p1.token0_symbol.clone(),
                            inter_symbol: p1.token1_symbol.clone(),
                            leg1_pool: p1.pool.clone(),
                            leg1_protocol: p1.protocol.clone(),
                            leg2_pool: p2.pool.clone(),
                            leg2_protocol: p2.protocol.clone(),
                        });
                }
                if borrowable.contains(&p1.token1_symbol) {
                    by_combo
                        .entry(combo.clone())
                        .or_default()
                        .push(SelectedCalibRoute {
                            protocol_combo: combo.clone(),
                            pair_label: p1.pair_label.clone(),
                            borrow_symbol: p1.token1_symbol.clone(),
                            inter_symbol: p1.token0_symbol.clone(),
                            leg1_pool: p1.pool.clone(),
                            leg1_protocol: p1.protocol.clone(),
                            leg2_pool: p2.pool.clone(),
                            leg2_protocol: p2.protocol.clone(),
                        });
                }
            }
        }
    }

    let mut seen_pair: BTreeSet<String> = BTreeSet::new();
    let mut seen_borrow: BTreeSet<String> = BTreeSet::new();
    let mut selected = Vec::new();
    for routes in by_combo.values() {
        let pick = routes
            .iter()
            .find(|r| !seen_pair.contains(&r.pair_label) && !seen_borrow.contains(&r.borrow_symbol))
            .or_else(|| routes.iter().find(|r| !seen_pair.contains(&r.pair_label)))
            .or_else(|| {
                routes
                    .iter()
                    .find(|r| !seen_borrow.contains(&r.borrow_symbol))
            })
            .or_else(|| routes.first());
        if let Some(r) = pick {
            seen_pair.insert(r.pair_label.clone());
            seen_borrow.insert(r.borrow_symbol.clone());
            selected.push(r.clone());
        }
    }
    selected
}

fn find_free_port() -> Result<u16> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

fn redact_url(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        let host = rest.split('/').next().unwrap_or("");
        format!("{scheme}://{host}")
    } else {
        url.to_string()
    }
}

fn parse_hex_u64(v: Option<&serde_json::Value>) -> Option<u64> {
    v.and_then(|x| x.as_str())
        .and_then(|s| s.strip_prefix("0x"))
        .and_then(|h| u64::from_str_radix(h, 16).ok())
}

fn parse_hex_u128(v: Option<&serde_json::Value>) -> Option<u128> {
    v.and_then(|x| x.as_str())
        .and_then(|s| s.strip_prefix("0x"))
        .and_then(|h| u128::from_str_radix(h, 16).ok())
}

fn build_signed_eip1559_raw_tx(
    to: Address,
    calldata: Bytes,
    gas_limit: u64,
    max_fee_per_gas: u128,
    max_priority_fee_per_gas: u128,
) -> Result<Bytes> {
    let signer = PrivateKeySigner::from_str(ANVIL_THROW_AWAY_KEY)?;
    let mut tx = TxEip1559 {
        chain_id: BASE_CHAIN_ID,
        nonce: 1,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Call(to),
        value: U256::ZERO,
        access_list: Default::default(),
        input: calldata,
    };
    let sig = signer.sign_transaction_sync(&mut tx)?;
    let signed = tx.into_signed(sig);
    let mut out = Vec::new();
    TxEnvelope::Eip1559(signed).encode_2718(&mut out);
    Ok(Bytes::from(out))
}

async fn wait_for_anvil(anvil_url: &str) -> Result<()> {
    let p = ProviderBuilder::new().on_http(anvil_url.parse()?);
    for _ in 0..80 {
        if p.get_block_number().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    anyhow::bail!("Timed out waiting for Anvil at {anvil_url}")
}

fn checked_flash_fee(loan: u128, pct_e18: U256) -> Option<u128> {
    let scale = U256::from(1_000_000_000_000_000_000u128);
    let num = U256::from(loan).checked_mul(pct_e18)?;
    let rounded = num.checked_add(scale - U256::from(1u8))? / scale;
    u128::try_from(rounded).ok()
}

fn parse_args() -> Result<(String, PathBuf, PathBuf, PathBuf, PathBuf)> {
    let mut rpc_url = DEFAULT_RPC_URL.to_string();
    let mut registry =
        PathBuf::from("reports/phase_0_8_0_2_5_1_expanded_market_universe_corrected.json");
    let mut output = PathBuf::from("reports/phase_0_8_0_2_8_route_family_gas_calibration.json");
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
        .context("Bytecode missing 0x prefix")?;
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
        .context("missing fork block hash")?
        .to_string();
    let fork_hash = B256::from_str(&fork_hash_str)?;
    let bid = BlockId::Hash(fork_hash.into());
    let base_fee_opt = parse_hex_u128(blk_json.get("baseFeePerGas"));

    let vault_addr = Address::from_str(BALANCER_V2_VAULT)?;
    let vault = IBalancerVaultGc::new(vault_addr, &primary);
    let oracle =
        IGasPriceOracleCost::new(Address::from_str(BASE_GAS_PRICE_ORACLE_ADDRESS)?, &primary);
    let bal_pct_opt: Option<U256> = match vault.getProtocolFeesCollector().block(bid).call().await {
        Ok(c) => IProtocolFeesCollectorGc::new(c._0, &primary)
            .getFlashLoanFeePercentage()
            .block(bid)
            .call()
            .await
            .ok()
            .map(|r| r._0),
        Err(_) => None,
    };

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
    let selected = select_calibration_routes(&eligible_pools, &borrowable);

    // Collect all 4 canonical swap routers to approve once on FlashArbExecutor.
    let mut routers: BTreeSet<Address> = BTreeSet::new();
    for proto in ["UniswapV2", "UniswapV3", "AerodromeV2", "AerodromeCL"] {
        routers.insert(swap_router_for_protocol(proto)?);
    }

    // Spawn ephemeral local Anvil fork at exact snapshot block.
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
        .spawn()
        .context("Failed to spawn anvil")?;
    let _guard = AnvilGuard(child);
    wait_for_anvil(&anvil_url).await?;

    let anvil = ProviderBuilder::new().on_http(anvil_url.parse()?);
    let owner = Address::from_str(ANVIL_OWNER_ADDR)?;

    // Deploy FlashArbExecutor once and approve all registry routers.
    let args_encoded = (vault_addr, owner, U256::ZERO).abi_encode_params();
    let mut deploy_data = Vec::with_capacity(creation_bytecode.len() + args_encoded.len());
    deploy_data.extend_from_slice(&creation_bytecode);
    deploy_data.extend_from_slice(&args_encoded);
    let d_hash: String = anvil
        .raw_request(
            "eth_sendTransaction".into(),
            (serde_json::json!({
                "from": format!("{owner:?}"),
                "data": format!("0x{}", alloy::hex::encode(&deploy_data)),
                "gas": "0x500000",
            }),),
        )
        .await?;
    let mut d_rcpt = serde_json::Value::Null;
    for _ in 0..80 {
        if let Ok(r) = anvil
            .raw_request::<_, serde_json::Value>("eth_getTransactionReceipt".into(), (d_hash.clone(),))
            .await
        {
            if !r.is_null() {
                d_rcpt = r;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let exec_addr = Address::from_str(
        d_rcpt["contractAddress"]
            .as_str()
            .with_context(|| format!("Missing contractAddress from deploy receipt: {d_rcpt}"))?,
    )?;
    for r in &routers {
        let cd = IFlashArbExecutorAdminGc::setApprovedRouterCall {
            _router: *r,
            _approved: true,
        }
        .abi_encode();
        let _: String = anvil
            .raw_request(
                "eth_sendTransaction".into(),
                (serde_json::json!({
                    "from": format!("{owner:?}"),
                    "to": format!("{exec_addr:?}"),
                    "data": format!("0x{}", alloy::hex::encode(&cd)),
                    "gas": "0x30000",
                }),),
            )
            .await?;
    }

    // Impersonate Balancer Vault inside local ephemeral fork for diagnostic full-path seeding only.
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

    let mut measurements: Vec<GasMeasurementRecord> = Vec::new();
    let mut diag_by_combo: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut diag_by_pair: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut diag_by_borrow: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut rev_by_combo: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut diag_att = 0usize;
    let mut diag_ok = 0usize;
    let mut rev_att = 0usize;
    let mut rev_ok = 0usize;

    for rt in &selected {
        let p1 = pool_map[&rt.leg1_pool];
        let p2 = pool_map[&rt.leg2_pool];
        let b_addr = token_addrs[&rt.borrow_symbol];
        let i_addr = token_addrs[&rt.inter_symbol];
        let b_dec = token_decs[&rt.borrow_symbol];
        let s1 = SwapLegSpec {
            kind: to_dex_kind(&p1.protocol)?,
            router: swap_router_for_protocol(&p1.protocol)?,
            factory: Address::from_str(&p1.factory)?,
            fee_or_tick_spacing: p1.fee_or_tick_spacing,
            stable: p1.stable,
        };
        let s2 = SwapLegSpec {
            kind: to_dex_kind(&p2.protocol)?,
            router: swap_router_for_protocol(&p2.protocol)?,
            factory: Address::from_str(&p2.factory)?,
            fee_or_tick_spacing: p2.fee_or_tick_spacing,
            stable: p2.stable,
        };

        for (size_label, loan) in loan_sizes_for_symbol(&rt.borrow_symbol, b_dec)? {
            for mode in ["diagnostic_full_path_seeded", "production_revert_unseeded"] {
                let snap_id: String = anvil.raw_request("evm_snapshot".into(), ()).await?;
                let min_profit = if mode == "diagnostic_full_path_seeded" {
                    // Seed executor with a 10% buffer of borrowed token inside ephemeral local fork so
                    // even negative-spread routes complete full flash loan -> Leg 1 -> Leg 2 -> repay.
                    let seed = U256::from(loan);
                    let xfer = IERC20TransferGc::transferCall {
                        to: exec_addr,
                        value: seed,
                    }
                    .abi_encode();
                    let _ = anvil
                        .raw_request::<_, String>(
                            "eth_sendTransaction".into(),
                            (serde_json::json!({
                                "from": format!("{vault_addr:?}"),
                                "to": format!("{b_addr:?}"),
                                "data": format!("0x{}", alloy::hex::encode(&xfer)),
                                "gas": "0x30000",
                            }),),
                        )
                        .await;
                    U256::ZERO
                } else {
                    U256::from(1u8)
                };

                let calldata = encode_execute_arbitrage_multi(
                    b_addr,
                    loan,
                    s1.clone(),
                    s2.clone(),
                    i_addr,
                    min_profit,
                )?;
                let tx_obj = serde_json::json!({
                    "from": format!("{owner:?}"),
                    "to": format!("{exec_addr:?}"),
                    "data": format!("0x{}", alloy::hex::encode(&calldata)),
                    "gas": "0x1e8480",
                });
                let est_gas = anvil
                    .raw_request::<_, String>("eth_estimateGas".into(), (tx_obj.clone(),))
                    .await
                    .ok()
                    .and_then(|s| {
                        s.strip_prefix("0x")
                            .and_then(|h| u64::from_str_radix(h, 16).ok())
                    });

                let (status_ok, gas_used, rev_reason) = match anvil
                    .raw_request::<_, String>("eth_sendTransaction".into(), (tx_obj,))
                    .await
                {
                    Ok(th) => {
                        let mut rcpt_found = serde_json::Value::Null;
                        for _ in 0..40 {
                            if let Ok(r) = anvil
                                .raw_request::<_, serde_json::Value>(
                                    "eth_getTransactionReceipt".into(),
                                    (th.clone(),),
                                )
                                .await
                            {
                                if !r.is_null() {
                                    rcpt_found = r;
                                    break;
                                }
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                        if !rcpt_found.is_null() {
                            let ok = rcpt_found
                                .get("status")
                                .and_then(|v| v.as_str())
                                .map(|s| s == "0x1");
                            let gu = parse_hex_u64(rcpt_found.get("gasUsed"));
                            let rr = if ok == Some(false) {
                                Some("reverted (status=0x0)".to_string())
                            } else {
                                None
                            };
                            (ok, gu, rr)
                        } else {
                            (None, None, Some("receipt timeout on Anvil".to_string()))
                        }
                    }
                    Err(e) => (Some(false), None, Some(e.to_string())),
                };

                let _: bool = anvil.raw_request("evm_revert".into(), (snap_id,)).await?;

                // Compute separate L1 data fee (signed EIP-1559 envelope) & L2 execution fee.
                let l1_opt = if let Some(bf) = base_fee_opt {
                    let gu_for_env = gas_used.or(est_gas).unwrap_or(500_000);
                    if let Some(max_f) = bf.checked_add(10_000_000) {
                        build_signed_eip1559_raw_tx(
                            exec_addr,
                            calldata.clone(),
                            gu_for_env,
                            max_f,
                            1_000_000,
                        )
                        .ok()
                        .and_then(|env| {
                            let _ = &env;
                            Some(env)
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let l1_fee_str = if let Some(env) = l1_opt {
                    oracle
                        .getL1Fee(env)
                        .block(bid)
                        .call()
                        .await
                        .ok()
                        .map(|r| r._0.to_string())
                } else {
                    None
                };
                let l2_fee_str = match (base_fee_opt, gas_used) {
                    (Some(bf), Some(gu)) => bf.checked_mul(gu as u128).map(|v| v.to_string()),
                    _ => None,
                };
                let flash_str = bal_pct_opt
                    .and_then(|pct| checked_flash_fee(loan, pct))
                    .map(|v| v.to_string());

                if mode == "diagnostic_full_path_seeded" {
                    diag_att += 1;
                    if status_ok == Some(true) {
                        diag_ok += 1;
                        if let Some(gu) = gas_used {
                            diag_by_combo
                                .entry(rt.protocol_combo.clone())
                                .or_default()
                                .push(gu);
                            diag_by_pair
                                .entry(rt.pair_label.clone())
                                .or_default()
                                .push(gu);
                            diag_by_borrow
                                .entry(rt.borrow_symbol.clone())
                                .or_default()
                                .push(gu);
                        }
                    }
                } else {
                    rev_att += 1;
                    if status_ok == Some(false) {
                        rev_ok += 1;
                        if let Some(gu) = gas_used {
                            rev_by_combo
                                .entry(rt.protocol_combo.clone())
                                .or_default()
                                .push(gu);
                        }
                    }
                }

                measurements.push(GasMeasurementRecord {
                    protocol_combo: rt.protocol_combo.clone(),
                    pair_label: rt.pair_label.clone(),
                    borrow_symbol: rt.borrow_symbol.clone(),
                    inter_symbol: rt.inter_symbol.clone(),
                    leg1_pool: rt.leg1_pool.clone(),
                    leg2_pool: rt.leg2_pool.clone(),
                    loan_amount_raw: loan.to_string(),
                    size_tier: size_label.clone(),
                    mode: mode.to_string(),
                    calldata_hex: format!("0x{}", alloy::hex::encode(&calldata)),
                    calldata_len_bytes: calldata.len(),
                    eth_estimate_gas: est_gas,
                    tx_status_success: status_ok,
                    receipt_gas_used: gas_used,
                    revert_reason: rev_reason,
                    l1_fee_eth_wei: l1_fee_str,
                    l2_fee_at_base_fee_eth_wei: l2_fee_str,
                    flash_fee_borrow_unit: flash_str,
                });
            }
        }
    }

    let report = GasCalibrationReport {
        chain_id: BASE_CHAIN_ID,
        phase: "0.8.0.2.8".to_string(),
        title: "Route-Family Gas Calibration via Isolated Anvil Fork Simulations".to_string(),
        rpc_url_redacted: redact_url(&rpc_url),
        fork_block_number: fork_block,
        fork_block_hash: fork_hash_str,
        base_fee_per_gas_wei: base_fee_opt,
        balancer_flash_fee_pct_e18: bal_pct_opt.map(|v| v.to_string()),
        anvil_version: anvil_ver,
        executor_compiler_version: exec_solc_ver,
        executor_creation_bytecode_len_bytes: creation_bytecode.len(),
        executor_creation_bytecode_keccak256: exec_bc_hash,
        routes_selected_count: selected.len(),
        diagnostic_attempts: diag_att,
        diagnostic_succeeded: diag_ok,
        revert_attempts: rev_att,
        revert_confirmed: rev_ok,
        diagnostic_gas_by_protocol_combo: diag_by_combo
            .into_iter()
            .filter_map(|(k, v)| summarize_gas_samples(v).map(|s| (k, s)))
            .collect(),
        diagnostic_gas_by_pair: diag_by_pair
            .into_iter()
            .filter_map(|(k, v)| summarize_gas_samples(v).map(|s| (k, s)))
            .collect(),
        diagnostic_gas_by_borrow_symbol: diag_by_borrow
            .into_iter()
            .filter_map(|(k, v)| summarize_gas_samples(v).map(|s| (k, s)))
            .collect(),
        revert_gas_by_protocol_combo: rev_by_combo
            .into_iter()
            .filter_map(|(k, v)| summarize_gas_samples(v).map(|s| (k, s)))
            .collect(),
        limitations: vec![
            "Measured at a single snapshot block (75919691) across 1 representative route per protocol combination and 2 input sizes.".to_string(),
            "Diagnostic full-path seeding is strictly local inside the ephemeral Anvil fork via impersonated Balancer Vault transfer before snapshot revert; zero mainnet funds or tx.".to_string(),
            "Gas measurements alone do not establish profitable arbitrage opportunities.".to_string(),
        ],
        measurements,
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
        "Phase 0.8.0.2.8 complete: routes={} diag_ok={}/{} rev_ok={}/{} combos_measured={}",
        report.routes_selected_count,
        report.diagnostic_succeeded,
        report.diagnostic_attempts,
        report.revert_confirmed,
        report.revert_attempts,
        report.diagnostic_gas_by_protocol_combo.len(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nearest_rank_and_summary_gating() {
        assert_eq!(summarize_gas_samples(vec![]), None);
        let s2 = summarize_gas_samples(vec![400_000, 350_000]).unwrap();
        assert_eq!(s2.min, 350_000);
        assert_eq!(s2.max, 400_000);
        assert_eq!(s2.p50, 350_000);
        assert_eq!(s2.p95, None);

        let s5 = summarize_gas_samples(vec![100, 200, 300, 400, 500]).unwrap();
        assert_eq!(s5.p50, 300);
        assert_eq!(s5.p95, Some(500));
    }

    #[test]
    fn test_checked_flash_fee_and_loan_sizes() {
        assert_eq!(checked_flash_fee(1_000_000, U256::ZERO), Some(0));
        assert_eq!(
            checked_flash_fee(1_000_000, U256::from(500_000_000_000_000u128)),
            Some(500)
        );
        let w = loan_sizes_for_symbol("WETH", 18).unwrap();
        assert!(w[1].1 == w[0].1 * 5);
        assert!(loan_sizes_for_symbol("UNKNOWN", 40).is_err());
    }

    #[test]
    fn test_route_selector_covers_distinct_combos_and_borrows() {
        let mk = |pool: &str, proto: &str, pair: &str, t0: &str, t1: &str| RegistryPool {
            pool: pool.to_string(),
            protocol: proto.to_string(),
            pair_label: pair.to_string(),
            token0_symbol: t0.to_string(),
            token1_symbol: t1.to_string(),
            factory: "0x0".to_string(),
            router_or_quoter: "0x0".to_string(),
            fee_or_tick_spacing: 100,
            stable: false,
        };
        let pools = vec![
            mk("0x1", "UniswapV2", "DAI/USDC", "DAI", "USDC"),
            mk("0x2", "AerodromeCL", "DAI/USDC", "DAI", "USDC"),
            mk("0x3", "UniswapV3", "WETH/cbBTC", "WETH", "cbBTC"),
            mk("0x4", "AerodromeV2", "WETH/cbBTC", "WETH", "cbBTC"),
        ];
        let borrow: BTreeSet<String> = ["DAI", "USDC", "WETH", "cbBTC"]
            .into_iter()
            .map(String::from)
            .collect();
        let picked = select_calibration_routes(&pools, &borrow);
        let combos: BTreeSet<_> = picked.iter().map(|r| r.protocol_combo.as_str()).collect();
        assert!(combos.contains("UniswapV2->AerodromeCL"));
        assert!(combos.contains("AerodromeCL->UniswapV2"));
        assert!(combos.contains("UniswapV3->AerodromeV2"));
        assert!(combos.contains("AerodromeV2->UniswapV3"));
    }
}
