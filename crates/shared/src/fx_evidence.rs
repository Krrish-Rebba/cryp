use alloy::primitives::{Address, B256, U256};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Conservative intra-pool price impact ceiling for FX reference quotes (200 bps = 2%).
pub const MAX_FX_INTRA_POOL_IMPACT_BPS: u64 = 200;
/// Conservative cross-pool dispersion ceiling across independent FX reference pools (500 bps = 5%).
pub const MAX_FX_CROSS_POOL_DISPERSION_BPS: u64 = 500;
/// Minimum number of distinct validated pools required to derive a non-identity FX reference rate.
pub const MIN_FX_SOURCE_POOLS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetIdentity {
    pub chain_id: u64,
    pub symbol: String,
    pub address: Address,
    pub decimals: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FxDirection {
    /// Quote token raw units per 1 whole base token (10^base_decimals wei).
    QuoteRawPerWholeBase,
    /// Exact 1:1 identity (ONLY valid when base == quote == verified wrapped-native asset).
    IdentityOneToOne,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FxQuoteProvenance {
    ExactBlockRpcQuoter,
    Identity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CostProvenance {
    ActualOnChain,
    EstimatedHistoricalOracle,
    HypotheticalScenario,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FxPoolQuote {
    pub chain_id: u64,
    pub block_number: u64,
    pub block_hash: B256,
    pub pool: Address,
    pub protocol: String,
    pub base_asset: AssetIdentity,
    pub quote_asset: AssetIdentity,
    pub amount_in_base_wei: u128,
    pub amount_out_quote_raw: u128,
    pub provenance: FxQuoteProvenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockFxRate {
    pub chain_id: u64,
    pub block_number: u64,
    pub block_hash: B256,
    pub base_asset: AssetIdentity,
    pub quote_asset: AssetIdentity,
    pub direction: FxDirection,
    /// Central reference rate: deterministic median quote raw units per `10^base_decimals` base wei.
    pub quote_raw_per_whole_base: U256,
    /// Conservative cost-conversion rate: highest accepted quote rate across all accepted
    /// samples within each pool and across all accepted pools (never understates ETH cost
    /// relative to any accepted sample in the reference set).
    pub conservative_max_quote_raw_per_whole_base: U256,
    pub source_pools: Vec<Address>,
    pub pool_rates_sorted: Vec<String>,
    pub intra_pool_max_impact_bps: Option<u64>,
    pub cross_pool_dispersion_bps: u64,
    pub method: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvertedCost {
    pub eth_cost_wei: u128,
    /// Cost converted using the central median reference rate with ceiling rounding.
    pub converted_token_raw: u128,
    /// Cost converted using `conservative_max_quote_raw_per_whole_base` with ceiling rounding.
    pub converted_token_raw_conservative_max: u128,
    pub target_asset: AssetIdentity,
    pub wrapped_native_asset: AssetIdentity,
    pub block_number: u64,
    pub block_hash: B256,
    pub cost_provenance: CostProvenance,
    pub rounding_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FxError {
    MissingFxEvidence,
    ChainMismatch {
        expected: u64,
        got: u64,
    },
    BlockMismatch {
        expected: u64,
        got: u64,
    },
    BlockHashMismatch {
        expected: B256,
        got: B256,
    },
    AssetMismatch {
        reason: String,
    },
    InvalidProvenance,
    InsufficientPools {
        got: usize,
        required: usize,
    },
    ZeroQuoteAmount,
    IntraPoolImpactExceeded {
        pool: Address,
        impact_bps: u64,
        limit_bps: u64,
    },
    CrossPoolDispersionExceeded {
        dispersion_bps: u64,
        limit_bps: u64,
    },
    ArithmeticOverflow,
}

impl fmt::Display for FxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for FxError {}

fn pow10_u256(decimals: u8) -> Result<U256, FxError> {
    if decimals > 36 {
        return Err(FxError::ArithmeticOverflow);
    }
    Ok(U256::from(10u8).pow(U256::from(decimals)))
}

fn compute_pool_rate_floor(
    amount_in_base_wei: u128,
    amount_out_quote_raw: u128,
    base_decimals: u8,
) -> Result<U256, FxError> {
    if amount_in_base_wei == 0 || amount_out_quote_raw == 0 {
        return Err(FxError::ZeroQuoteAmount);
    }
    let scale = pow10_u256(base_decimals)?;
    let num = U256::from(amount_out_quote_raw)
        .checked_mul(scale)
        .ok_or(FxError::ArithmeticOverflow)?;
    Ok(num / U256::from(amount_in_base_wei))
}

fn bps_diff(high: U256, low: U256, denom: U256) -> Result<u64, FxError> {
    if denom.is_zero() {
        return Err(FxError::ZeroQuoteAmount);
    }
    let diff = high.checked_sub(low).ok_or(FxError::ArithmeticOverflow)?;
    let num = diff
        .checked_mul(U256::from(10_000u64))
        .ok_or(FxError::ArithmeticOverflow)?;
    let q = num / denom;
    u64::try_from(q).map_err(|_| FxError::ArithmeticOverflow)
}

/// Constructs an exact 1:1 identity rate for `base == quote` on `chain_id`.
/// Note: callers converting ETH costs MUST also pass the verified `wrapped_native` asset to
/// `convert_eth_wei_to_token_raw_checked`, which rejects identity rates for any non-wrapped-native asset.
pub fn identity_block_fx_rate(
    chain_id: u64,
    block_number: u64,
    block_hash: B256,
    asset: AssetIdentity,
) -> Result<BlockFxRate, FxError> {
    if asset.chain_id != chain_id {
        return Err(FxError::ChainMismatch {
            expected: chain_id,
            got: asset.chain_id,
        });
    }
    let scale = pow10_u256(asset.decimals)?;
    Ok(BlockFxRate {
        chain_id,
        block_number,
        block_hash,
        base_asset: asset.clone(),
        quote_asset: asset,
        direction: FxDirection::IdentityOneToOne,
        quote_raw_per_whole_base: scale,
        conservative_max_quote_raw_per_whole_base: scale,
        source_pools: Vec::new(),
        pool_rates_sorted: Vec::new(),
        intra_pool_max_impact_bps: Some(0),
        cross_pool_dispersion_bps: 0,
        method: "identity_one_to_one".to_string(),
    })
}

/// Derives a deterministic, block-specific FX rate from `>= 2` independently validated pools using
/// `ExactBlockRpcQuoter` provenance only:
/// - `quote_raw_per_whole_base` (central median): deterministic median of each pool's
///   smallest-input accepted sample rate (sorted by `(amount_in, rate)`).
/// - `conservative_max_quote_raw_per_whole_base`: maximum rate across ALL accepted samples
///   within each pool, and then across all accepted pools.
pub fn derive_block_fx_rate(
    expected_chain_id: u64,
    expected_block_number: u64,
    expected_block_hash: B256,
    expected_base: &AssetIdentity,
    expected_quote: &AssetIdentity,
    quotes: &[FxPoolQuote],
) -> Result<BlockFxRate, FxError> {
    if expected_base.chain_id != expected_chain_id {
        return Err(FxError::ChainMismatch {
            expected: expected_chain_id,
            got: expected_base.chain_id,
        });
    }
    if expected_quote.chain_id != expected_chain_id {
        return Err(FxError::ChainMismatch {
            expected: expected_chain_id,
            got: expected_quote.chain_id,
        });
    }
    if expected_base.address == expected_quote.address {
        return identity_block_fx_rate(
            expected_chain_id,
            expected_block_number,
            expected_block_hash,
            expected_base.clone(),
        );
    }

    let mut by_pool: BTreeMap<Address, Vec<(u128, U256)>> = BTreeMap::new();
    for q in quotes {
        if q.chain_id != expected_chain_id {
            return Err(FxError::ChainMismatch {
                expected: expected_chain_id,
                got: q.chain_id,
            });
        }
        if q.block_number != expected_block_number {
            return Err(FxError::BlockMismatch {
                expected: expected_block_number,
                got: q.block_number,
            });
        }
        if q.block_hash != expected_block_hash {
            return Err(FxError::BlockHashMismatch {
                expected: expected_block_hash,
                got: q.block_hash,
            });
        }
        if q.provenance != FxQuoteProvenance::ExactBlockRpcQuoter {
            return Err(FxError::InvalidProvenance);
        }
        if q.base_asset != *expected_base || q.quote_asset != *expected_quote {
            return Err(FxError::AssetMismatch {
                reason: "quote assets/decimals do not match expected pair".to_string(),
            });
        }
        let rate = compute_pool_rate_floor(
            q.amount_in_base_wei,
            q.amount_out_quote_raw,
            expected_base.decimals,
        )?;
        by_pool
            .entry(q.pool)
            .or_default()
            .push((q.amount_in_base_wei, rate));
    }

    if by_pool.len() < MIN_FX_SOURCE_POOLS {
        return Err(FxError::InsufficientPools {
            got: by_pool.len(),
            required: MIN_FX_SOURCE_POOLS,
        });
    }

    let mut max_intra_bps: Option<u64> = None;
    let mut selected_rates: Vec<(U256, Address)> = Vec::with_capacity(by_pool.len());
    let mut conservative_max_rate: Option<U256> = None;

    for (pool, mut samples) in by_pool {
        samples.sort_by_key(|(amt, rate)| (*amt, *rate));
        if samples.len() > 1 {
            let min_r = samples.iter().map(|(_, r)| *r).min().unwrap();
            let max_r = samples.iter().map(|(_, r)| *r).max().unwrap();
            let impact = bps_diff(max_r, min_r, min_r)?;
            if impact > MAX_FX_INTRA_POOL_IMPACT_BPS {
                return Err(FxError::IntraPoolImpactExceeded {
                    pool,
                    impact_bps: impact,
                    limit_bps: MAX_FX_INTRA_POOL_IMPACT_BPS,
                });
            }
            max_intra_bps = Some(max_intra_bps.unwrap_or(0).max(impact));
        }
        let conservative_pool_rate = samples
            .iter()
            .map(|(_, rate)| *rate)
            .max()
            .ok_or(FxError::ZeroQuoteAmount)?;
        conservative_max_rate = Some(conservative_max_rate.map_or(conservative_pool_rate, |cur| {
            cur.max(conservative_pool_rate)
        }));
        // Median uses each pool's smallest-input sample rate deterministically.
        selected_rates.push((samples[0].1, pool));
    }

    selected_rates.sort_by_key(|(r, p)| (*r, *p));
    let n = selected_rates.len();
    let median = if n % 2 == 1 {
        selected_rates[n / 2].0
    } else {
        let sum = selected_rates[n / 2 - 1]
            .0
            .checked_add(selected_rates[n / 2].0)
            .ok_or(FxError::ArithmeticOverflow)?;
        sum / U256::from(2u8)
    };
    let min_pool_rate = selected_rates[0].0;
    let max_pool_rate = selected_rates[n - 1].0;
    let dispersion_bps = bps_diff(max_pool_rate, min_pool_rate, median)?;
    if dispersion_bps > MAX_FX_CROSS_POOL_DISPERSION_BPS {
        return Err(FxError::CrossPoolDispersionExceeded {
            dispersion_bps,
            limit_bps: MAX_FX_CROSS_POOL_DISPERSION_BPS,
        });
    }
    let conservative_max_quote_raw_per_whole_base =
        conservative_max_rate.ok_or(FxError::ZeroQuoteAmount)?;

    Ok(BlockFxRate {
        chain_id: expected_chain_id,
        block_number: expected_block_number,
        block_hash: expected_block_hash,
        base_asset: expected_base.clone(),
        quote_asset: expected_quote.clone(),
        direction: FxDirection::QuoteRawPerWholeBase,
        quote_raw_per_whole_base: median,
        conservative_max_quote_raw_per_whole_base,
        source_pools: selected_rates.iter().map(|(_, p)| *p).collect(),
        pool_rates_sorted: selected_rates.iter().map(|(r, _)| r.to_string()).collect(),
        intra_pool_max_impact_bps: max_intra_bps,
        cross_pool_dispersion_bps: dispersion_bps,
        method: "median_and_conservative_max_exact_block_rpc_multi_pool".to_string(),
    })
}

fn convert_ceil_checked(eth_cost_wei: u128, rate: U256, base_scale: U256) -> Result<u128, FxError> {
    let prod = U256::from(eth_cost_wei)
        .checked_mul(rate)
        .ok_or(FxError::ArithmeticOverflow)?;
    let rounded = prod
        .checked_add(base_scale - U256::from(1u8))
        .ok_or(FxError::ArithmeticOverflow)?
        / base_scale;
    u128::try_from(rounded).map_err(|_| FxError::ArithmeticOverflow)
}

/// Converts an ETH-wei cost into `expected_target` raw units using **checked ceiling integer math**.
/// Strictly binds `fx.base_asset` to `expected_wrapped_native` (address, chain, decimals) and permits
/// `IdentityOneToOne` ONLY when `expected_target == expected_wrapped_native`.
/// Records BOTH median-ceil and conservative-max-pool-ceil conversions.
#[allow(clippy::too_many_arguments)]
pub fn convert_eth_wei_to_token_raw_checked(
    eth_cost_wei: u128,
    fx_opt: Option<&BlockFxRate>,
    expected_chain_id: u64,
    expected_block_number: u64,
    expected_block_hash: B256,
    expected_wrapped_native: &AssetIdentity,
    expected_target: &AssetIdentity,
    cost_provenance: CostProvenance,
) -> Result<ConvertedCost, FxError> {
    if expected_wrapped_native.chain_id != expected_chain_id
        || expected_wrapped_native.decimals != 18
    {
        return Err(FxError::AssetMismatch {
            reason: "wrapped_native must match expected_chain_id and have 18 decimals".to_string(),
        });
    }
    if expected_target.chain_id != expected_chain_id {
        return Err(FxError::ChainMismatch {
            expected: expected_chain_id,
            got: expected_target.chain_id,
        });
    }

    let fx = fx_opt.ok_or(FxError::MissingFxEvidence)?;
    if fx.chain_id != expected_chain_id {
        return Err(FxError::ChainMismatch {
            expected: expected_chain_id,
            got: fx.chain_id,
        });
    }
    if fx.block_number != expected_block_number {
        return Err(FxError::BlockMismatch {
            expected: expected_block_number,
            got: fx.block_number,
        });
    }
    if fx.block_hash != expected_block_hash {
        return Err(FxError::BlockHashMismatch {
            expected: expected_block_hash,
            got: fx.block_hash,
        });
    }
    if fx.base_asset != *expected_wrapped_native {
        return Err(FxError::AssetMismatch {
            reason: "FX base_asset does not match verified wrapped_native identity".to_string(),
        });
    }
    if fx.quote_asset != *expected_target {
        return Err(FxError::AssetMismatch {
            reason: "FX quote_asset does not match expected target asset".to_string(),
        });
    }

    let (converted_median, converted_max) = if fx.direction == FxDirection::IdentityOneToOne {
        if *expected_target != *expected_wrapped_native {
            return Err(FxError::AssetMismatch {
                reason: "IdentityOneToOne conversion is only permitted for wrapped_native asset"
                    .to_string(),
            });
        }
        (eth_cost_wei, eth_cost_wei)
    } else {
        if fx.source_pools.len() < MIN_FX_SOURCE_POOLS {
            return Err(FxError::InsufficientPools {
                got: fx.source_pools.len(),
                required: MIN_FX_SOURCE_POOLS,
            });
        }
        if fx.conservative_max_quote_raw_per_whole_base < fx.quote_raw_per_whole_base {
            return Err(FxError::AssetMismatch {
                reason: "conservative_max rate cannot be lower than median rate".to_string(),
            });
        }
        let base_scale = pow10_u256(fx.base_asset.decimals)?;
        let med = convert_ceil_checked(eth_cost_wei, fx.quote_raw_per_whole_base, base_scale)?;
        let max_c = convert_ceil_checked(
            eth_cost_wei,
            fx.conservative_max_quote_raw_per_whole_base,
            base_scale,
        )?;
        (med, max_c)
    };

    Ok(ConvertedCost {
        eth_cost_wei,
        converted_token_raw: converted_median,
        converted_token_raw_conservative_max: converted_max,
        target_asset: expected_target.clone(),
        wrapped_native_asset: expected_wrapped_native.clone(),
        block_number: expected_block_number,
        block_hash: expected_block_hash,
        cost_provenance,
        rounding_mode: if fx.direction == FxDirection::IdentityOneToOne {
            "exact_identity".to_string()
        } else {
            "ceil_median_and_conservative_max_pool".to_string()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn weth() -> AssetIdentity {
        AssetIdentity {
            chain_id: 8453,
            symbol: "WETH".to_string(),
            address: Address::from_str("0x4200000000000000000000000000000000000006").unwrap(),
            decimals: 18,
        }
    }

    fn fake_18dec() -> AssetIdentity {
        AssetIdentity {
            chain_id: 8453,
            symbol: "FAKE18".to_string(),
            address: Address::from_str("0x1111111111111111111111111111111111111111").unwrap(),
            decimals: 18,
        }
    }

    fn usdc() -> AssetIdentity {
        AssetIdentity {
            chain_id: 8453,
            symbol: "USDC".to_string(),
            address: Address::from_str("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913").unwrap(),
            decimals: 6,
        }
    }

    fn dai() -> AssetIdentity {
        AssetIdentity {
            chain_id: 8453,
            symbol: "DAI".to_string(),
            address: Address::from_str("0x50c5725949a6f0c72e6c4a641f24049a917db0cb").unwrap(),
            decimals: 18,
        }
    }

    fn cbbtc() -> AssetIdentity {
        AssetIdentity {
            chain_id: 8453,
            symbol: "cbBTC".to_string(),
            address: Address::from_str("0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf").unwrap(),
            decimals: 8,
        }
    }

    fn bh(b: u8) -> B256 {
        B256::repeat_byte(b)
    }

    fn mk_q(
        pool_b: u8,
        base: &AssetIdentity,
        quote: &AssetIdentity,
        ain: u128,
        aout: u128,
    ) -> FxPoolQuote {
        FxPoolQuote {
            chain_id: 8453,
            block_number: 100,
            block_hash: bh(0xaa),
            pool: Address::repeat_byte(pool_b),
            protocol: "UniswapV3".to_string(),
            base_asset: base.clone(),
            quote_asset: quote.clone(),
            amount_in_base_wei: ain,
            amount_out_quote_raw: aout,
            provenance: FxQuoteProvenance::ExactBlockRpcQuoter,
        }
    }

    #[test]
    fn test_rejects_dai_identity_and_arbitrary_18dec_base_asset() {
        // Valid WETH identity passes.
        let weth_id = identity_block_fx_rate(8453, 100, bh(0xaa), weth()).unwrap();
        let ok = convert_eth_wei_to_token_raw_checked(
            123_456,
            Some(&weth_id),
            8453,
            100,
            bh(0xaa),
            &weth(),
            &weth(),
            CostProvenance::ActualOnChain,
        )
        .unwrap();
        assert_eq!(ok.converted_token_raw, 123_456);
        assert_eq!(ok.converted_token_raw_conservative_max, 123_456);

        // DAI identity MUST be rejected!
        let dai_id = identity_block_fx_rate(8453, 100, bh(0xaa), dai()).unwrap();
        assert!(matches!(
            convert_eth_wei_to_token_raw_checked(
                123_456,
                Some(&dai_id),
                8453,
                100,
                bh(0xaa),
                &weth(),
                &dai(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::AssetMismatch { .. })
        ));

        // Arbitrary 18-dec base asset MUST be rejected even with 2 valid pools!
        let bad_fx = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &fake_18dec(),
            &usdc(),
            &[
                mk_q(
                    1,
                    &fake_18dec(),
                    &usdc(),
                    10_000_000_000_000_000,
                    20_000_000,
                ),
                mk_q(
                    2,
                    &fake_18dec(),
                    &usdc(),
                    10_000_000_000_000_000,
                    20_000_000,
                ),
            ],
        )
        .unwrap();
        assert!(matches!(
            convert_eth_wei_to_token_raw_checked(
                123_456,
                Some(&bad_fx),
                8453,
                100,
                bh(0xaa),
                &weth(),
                &usdc(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::AssetMismatch { .. })
        ));
    }

    #[test]
    fn test_conservative_max_rate_never_understates_cost_vs_median() {
        // Pool 1: 2000 USDC/ETH, Pool 2: 2020 USDC/ETH, Pool 3: 2040 USDC/ETH
        let usdc_fx = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            &[
                mk_q(1, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000),
                mk_q(2, &weth(), &usdc(), 10_000_000_000_000_000, 20_200_000),
                mk_q(3, &weth(), &usdc(), 10_000_000_000_000_000, 20_400_000),
            ],
        )
        .unwrap();
        assert_eq!(
            usdc_fx.quote_raw_per_whole_base,
            U256::from(2_020_000_000u64)
        );
        assert_eq!(
            usdc_fx.conservative_max_quote_raw_per_whole_base,
            U256::from(2_040_000_000u64)
        );
        let c = convert_eth_wei_to_token_raw_checked(
            1_000_000_000_000_000_000, // 1 ETH
            Some(&usdc_fx),
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            CostProvenance::EstimatedHistoricalOracle,
        )
        .unwrap();
        assert_eq!(c.converted_token_raw, 2_020_000_000);
        assert_eq!(c.converted_token_raw_conservative_max, 2_040_000_000);
        assert!(c.converted_token_raw_conservative_max > c.converted_token_raw);
    }

    #[test]
    fn test_conservative_max_rate_selects_highest_sample_for_both_orderings() {
        let small_in = 10_000_000_000_000_000u128; // 0.01 WETH
        let large_in = 50_000_000_000_000_000u128; // 0.05 WETH

        // Case A: Larger input yields a HIGHER quote-per-base rate than the smaller input.
        // Pool 1: small = 2000 USDC/ETH, large = 2030 USDC/ETH (150 bps <= 200 bps).
        // Pool 2: small = 2010 USDC/ETH, large = 2010 USDC/ETH.
        // Median uses smallest-probe rates: (2000 + 2010) / 2 = 2005 USDC/ETH.
        // Conservative max MUST select 2030 USDC/ETH (from Pool 1's larger input), NOT 2010.
        let fx_large_higher = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            &[
                mk_q(1, &weth(), &usdc(), small_in, 20_000_000),
                mk_q(1, &weth(), &usdc(), large_in, 101_500_000),
                mk_q(2, &weth(), &usdc(), small_in, 20_100_000),
                mk_q(2, &weth(), &usdc(), large_in, 100_500_000),
            ],
        )
        .unwrap();
        assert_eq!(
            fx_large_higher.quote_raw_per_whole_base,
            U256::from(2_005_000_000u64)
        );
        assert_eq!(
            fx_large_higher.conservative_max_quote_raw_per_whole_base,
            U256::from(2_030_000_000u64)
        );
        let cost_large_higher = convert_eth_wei_to_token_raw_checked(
            1_000_000_000_000_000_000,
            Some(&fx_large_higher),
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            CostProvenance::EstimatedHistoricalOracle,
        )
        .unwrap();
        assert_eq!(cost_large_higher.converted_token_raw, 2_005_000_000);
        assert_eq!(
            cost_large_higher.converted_token_raw_conservative_max,
            2_030_000_000
        );
        assert!(
            cost_large_higher.converted_token_raw_conservative_max
                >= cost_large_higher.converted_token_raw
        );

        // Case B: Smaller input yields a HIGHER quote-per-base rate than the larger input.
        // Pool 1: small = 2030 USDC/ETH, large = 2000 USDC/ETH (150 bps <= 200 bps).
        // Pool 2: small = 2010 USDC/ETH, large = 2005 USDC/ETH.
        // Median uses smallest-probe rates: (2030 + 2010) / 2 = 2020 USDC/ETH.
        // Conservative max MUST select 2030 USDC/ETH (from Pool 1's smaller input).
        let fx_small_higher = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            &[
                mk_q(1, &weth(), &usdc(), small_in, 20_300_000),
                mk_q(1, &weth(), &usdc(), large_in, 100_000_000),
                mk_q(2, &weth(), &usdc(), small_in, 20_100_000),
                mk_q(2, &weth(), &usdc(), large_in, 100_250_000),
            ],
        )
        .unwrap();
        assert_eq!(
            fx_small_higher.quote_raw_per_whole_base,
            U256::from(2_020_000_000u64)
        );
        assert_eq!(
            fx_small_higher.conservative_max_quote_raw_per_whole_base,
            U256::from(2_030_000_000u64)
        );
        let cost_small_higher = convert_eth_wei_to_token_raw_checked(
            1_000_000_000_000_000_000,
            Some(&fx_small_higher),
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            CostProvenance::EstimatedHistoricalOracle,
        )
        .unwrap();
        assert_eq!(cost_small_higher.converted_token_raw, 2_020_000_000);
        assert_eq!(
            cost_small_higher.converted_token_raw_conservative_max,
            2_030_000_000
        );
        assert!(
            cost_small_higher.converted_token_raw_conservative_max
                >= cost_small_higher.converted_token_raw
        );
    }

    #[test]
    fn test_cbbtc_rounding_dispersion_missing_stale_and_overflow() {
        let btc_fx = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &cbbtc(),
            &[
                mk_q(1, &weth(), &cbbtc(), 1_000_000_000_000_000_000, 3_000_000),
                mk_q(2, &weth(), &cbbtc(), 1_000_000_000_000_000_000, 3_003_000),
            ],
        )
        .unwrap();
        let c_btc = convert_eth_wei_to_token_raw_checked(
            100_000_000_000_000_000,
            Some(&btc_fx),
            8453,
            100,
            bh(0xaa),
            &weth(),
            &cbbtc(),
            CostProvenance::EstimatedHistoricalOracle,
        )
        .unwrap();
        assert_eq!(c_btc.converted_token_raw, 300_150);
        assert_eq!(c_btc.converted_token_raw_conservative_max, 300_300);

        // Missing FX
        assert_eq!(
            convert_eth_wei_to_token_raw_checked(
                100,
                None,
                8453,
                100,
                bh(0xaa),
                &weth(),
                &usdc(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::MissingFxEvidence)
        );
        // Stale block
        assert_eq!(
            convert_eth_wei_to_token_raw_checked(
                100,
                Some(&btc_fx),
                8453,
                101,
                bh(0xaa),
                &weth(),
                &cbbtc(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::BlockMismatch {
                expected: 101,
                got: 100
            })
        );
        // Overflow on u128::MAX
        let dai_fx = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &dai(),
            &[
                mk_q(
                    1,
                    &weth(),
                    &dai(),
                    10_000_000_000_000_000,
                    20_000_000_000_000_000_000,
                ),
                mk_q(
                    2,
                    &weth(),
                    &dai(),
                    10_000_000_000_000_000,
                    20_000_000_000_000_000_000,
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            convert_eth_wei_to_token_raw_checked(
                u128::MAX,
                Some(&dai_fx),
                8453,
                100,
                bh(0xaa),
                &weth(),
                &dai(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::ArithmeticOverflow)
        );
    }
}
