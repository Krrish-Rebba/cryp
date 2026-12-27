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
    /// Exact 1:1 identity (e.g., WETH -> WETH).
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
    /// Exact integer rate: quote token raw units per `10^base_asset.decimals` base wei.
    /// For WETH (18 dec) -> USDC (6 dec) at $2,000/ETH, this is `2_000_000_000`.
    pub quote_raw_per_whole_base: U256,
    pub source_pools: Vec<Address>,
    pub pool_rates_sorted: Vec<String>,
    pub intra_pool_max_impact_bps: Option<u64>,
    pub cross_pool_dispersion_bps: u64,
    pub method: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvertedCost {
    pub eth_cost_wei: u128,
    pub converted_token_raw: u128,
    pub target_asset: AssetIdentity,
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

/// Computes `ceil(amount_out_quote_raw * 10^base_decimals / amount_in_base_wei)` conservatively?
/// Actually for **reference rate** from a swap quote, floor (`amount_out * 10^base_dec / amount_in`)
/// is conservative for profit valuation; when converting **costs**, `convert_eth_wei_to_token_raw_checked`
/// applies **ceiling rounding** so costs are never understated.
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

/// Constructs an exact 1:1 identity rate for `base == quote` (e.g., WETH -> WETH).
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
        source_pools: Vec::new(),
        pool_rates_sorted: Vec::new(),
        intra_pool_max_impact_bps: Some(0),
        cross_pool_dispersion_bps: 0,
        method: "identity_one_to_one".to_string(),
    })
}

/// Derives a deterministic, block-specific median FX reference rate from `>= 2` independently
/// validated pools using `ExactBlockRpcQuoter` provenance only.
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

    for (pool, mut samples) in by_pool {
        // Deterministic ordering: smallest input size first (lowest price impact).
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
        selected_rates.push((samples[0].1, pool));
    }

    // Sort deterministically by (rate, pool_address).
    selected_rates.sort_by_key(|(r, p)| (*r, *p));
    let n = selected_rates.len();
    let median = if n % 2 == 1 {
        selected_rates[n / 2].0
    } else {
        // Conservative upper-biased median average for cost conversion safety?
        // Use exact midpoint floor here; cost conversion applies ceiling rounding.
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

    Ok(BlockFxRate {
        chain_id: expected_chain_id,
        block_number: expected_block_number,
        block_hash: expected_block_hash,
        base_asset: expected_base.clone(),
        quote_asset: expected_quote.clone(),
        direction: FxDirection::QuoteRawPerWholeBase,
        quote_raw_per_whole_base: median,
        source_pools: selected_rates.iter().map(|(_, p)| *p).collect(),
        pool_rates_sorted: selected_rates.iter().map(|(r, _)| r.to_string()).collect(),
        intra_pool_max_impact_bps: max_intra_bps,
        cross_pool_dispersion_bps: dispersion_bps,
        method: "median_exact_block_rpc_multi_pool".to_string(),
    })
}

/// Converts an ETH-wei cost into `target_asset` raw units using **checked ceiling integer math**:
/// `ceil(eth_cost_wei * fx.quote_raw_per_whole_base / 10^18)`.
/// Fails closed on missing/stale/mismatched FX evidence or arithmetic overflow.
pub fn convert_eth_wei_to_token_raw_checked(
    eth_cost_wei: u128,
    fx_opt: Option<&BlockFxRate>,
    expected_chain_id: u64,
    expected_block_number: u64,
    expected_block_hash: B256,
    expected_target: &AssetIdentity,
    cost_provenance: CostProvenance,
) -> Result<ConvertedCost, FxError> {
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
    if fx.base_asset.decimals != 18 || fx.quote_asset != *expected_target {
        return Err(FxError::AssetMismatch {
            reason: "FX base must be 18-dec ETH/WETH and quote must match target asset".to_string(),
        });
    }
    if fx.direction != FxDirection::IdentityOneToOne && fx.source_pools.len() < MIN_FX_SOURCE_POOLS
    {
        return Err(FxError::InsufficientPools {
            got: fx.source_pools.len(),
            required: MIN_FX_SOURCE_POOLS,
        });
    }

    let converted = if fx.direction == FxDirection::IdentityOneToOne {
        eth_cost_wei
    } else {
        let base_scale = pow10_u256(fx.base_asset.decimals)?;
        let prod = U256::from(eth_cost_wei)
            .checked_mul(fx.quote_raw_per_whole_base)
            .ok_or(FxError::ArithmeticOverflow)?;
        // Ceiling division: (prod + base_scale - 1) / base_scale
        let rounded = prod
            .checked_add(base_scale - U256::from(1u8))
            .ok_or(FxError::ArithmeticOverflow)?
            / base_scale;
        u128::try_from(rounded).map_err(|_| FxError::ArithmeticOverflow)?
    };

    Ok(ConvertedCost {
        eth_cost_wei,
        converted_token_raw: converted,
        target_asset: expected_target.clone(),
        block_number: expected_block_number,
        block_hash: expected_block_hash,
        cost_provenance,
        rounding_mode: if fx.direction == FxDirection::IdentityOneToOne {
            "exact_identity".to_string()
        } else {
            "ceil_conservative_cost".to_string()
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
    fn test_weth_identity_and_usdc_dai_cbbtc_cost_conversion_rounding() {
        let id = identity_block_fx_rate(8453, 100, bh(0xaa), weth()).unwrap();
        let c_weth = convert_eth_wei_to_token_raw_checked(
            123_456,
            Some(&id),
            8453,
            100,
            bh(0xaa),
            &weth(),
            CostProvenance::ActualOnChain,
        )
        .unwrap();
        assert_eq!(c_weth.converted_token_raw, 123_456);
        assert_eq!(c_weth.rounding_mode, "exact_identity");

        // 0.01 WETH -> 20 USDC => rate = 2,000 USDC (2_000_000_000 raw per 1 ETH)
        let usdc_fx = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            &[
                mk_q(1, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000),
                mk_q(2, &weth(), &usdc(), 10_000_000_000_000_000, 20_020_000),
            ],
        )
        .unwrap();
        // 1 wei ETH cost must round UP to 1 raw USDC (conservative ceiling rounding!)
        let tiny_usdc = convert_eth_wei_to_token_raw_checked(
            1,
            Some(&usdc_fx),
            8453,
            100,
            bh(0xaa),
            &usdc(),
            CostProvenance::EstimatedHistoricalOracle,
        )
        .unwrap();
        assert_eq!(tiny_usdc.converted_token_raw, 1);
        assert_eq!(tiny_usdc.rounding_mode, "ceil_conservative_cost");

        // DAI (18 dec): 0.01 WETH -> 20 DAI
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
        let c_dai = convert_eth_wei_to_token_raw_checked(
            1_000_000_000_000_000,
            Some(&dai_fx),
            8453,
            100,
            bh(0xaa),
            &dai(),
            CostProvenance::HypotheticalScenario,
        )
        .unwrap();
        assert_eq!(c_dai.converted_token_raw, 2_000_000_000_000_000_000);

        // cbBTC (8 dec): 1 WETH -> 0.03 cbBTC (3_000_000 sats)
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
            100_000_000_000_000_000, // 0.1 ETH
            Some(&btc_fx),
            8453,
            100,
            bh(0xaa),
            &cbbtc(),
            CostProvenance::EstimatedHistoricalOracle,
        )
        .unwrap();
        // median = 3_001_500 sats/ETH -> 0.1 ETH = 300_150 sats
        assert_eq!(c_btc.converted_token_raw, 300_150);
    }

    #[test]
    fn test_rejects_single_pool_dispersion_impact_and_order_independence() {
        // < 2 pools rejected
        assert_eq!(
            derive_block_fx_rate(
                8453,
                100,
                bh(0xaa),
                &weth(),
                &usdc(),
                &[mk_q(
                    1,
                    &weth(),
                    &usdc(),
                    10_000_000_000_000_000,
                    20_000_000
                )],
            ),
            Err(FxError::InsufficientPools {
                got: 1,
                required: 2
            })
        );

        // > 500 bps cross-pool dispersion rejected
        assert!(matches!(
            derive_block_fx_rate(
                8453,
                100,
                bh(0xaa),
                &weth(),
                &usdc(),
                &[
                    mk_q(1, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000),
                    mk_q(2, &weth(), &usdc(), 10_000_000_000_000_000, 22_000_000),
                ],
            ),
            Err(FxError::CrossPoolDispersionExceeded { .. })
        ));

        // > 200 bps intra-pool impact rejected
        assert!(matches!(
            derive_block_fx_rate(
                8453,
                100,
                bh(0xaa),
                &weth(),
                &usdc(),
                &[
                    mk_q(1, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000),
                    mk_q(1, &weth(), &usdc(), 100_000_000_000_000_000, 190_000_000),
                    mk_q(2, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000),
                ],
            ),
            Err(FxError::IntraPoolImpactExceeded { .. })
        ));

        // Order-independent deterministic median
        let q1 = mk_q(1, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000);
        let q2 = mk_q(2, &weth(), &usdc(), 10_000_000_000_000_000, 20_100_000);
        let q3 = mk_q(3, &weth(), &usdc(), 10_000_000_000_000_000, 20_200_000);
        let a = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            &[q1.clone(), q2.clone(), q3.clone()],
        )
        .unwrap();
        let b = derive_block_fx_rate(8453, 100, bh(0xaa), &weth(), &usdc(), &[q3, q1, q2]).unwrap();
        assert_eq!(a.quote_raw_per_whole_base, b.quote_raw_per_whole_base);
        assert_eq!(a.source_pools, b.source_pools);
    }

    #[test]
    fn test_rejects_missing_stale_wrong_asset_and_overflow() {
        assert_eq!(
            convert_eth_wei_to_token_raw_checked(
                100,
                None,
                8453,
                100,
                bh(0xaa),
                &usdc(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::MissingFxEvidence)
        );
        let fx = derive_block_fx_rate(
            8453,
            100,
            bh(0xaa),
            &weth(),
            &usdc(),
            &[
                mk_q(1, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000),
                mk_q(2, &weth(), &usdc(), 10_000_000_000_000_000, 20_000_000),
            ],
        )
        .unwrap();
        assert_eq!(
            convert_eth_wei_to_token_raw_checked(
                100,
                Some(&fx),
                8453,
                101,
                bh(0xaa),
                &usdc(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::BlockMismatch {
                expected: 101,
                got: 100
            })
        );
        assert_eq!(
            convert_eth_wei_to_token_raw_checked(
                100,
                Some(&fx),
                8453,
                100,
                bh(0xbb),
                &usdc(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::BlockHashMismatch {
                expected: bh(0xbb),
                got: bh(0xaa)
            })
        );
        assert!(matches!(
            convert_eth_wei_to_token_raw_checked(
                100,
                Some(&fx),
                8453,
                100,
                bh(0xaa),
                &dai(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::AssetMismatch { .. })
        ));
        // Overflow on u128::MAX with large DAI rate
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
                &dai(),
                CostProvenance::ActualOnChain,
            ),
            Err(FxError::ArithmeticOverflow)
        );
    }
}
