use crate::opportunity_verifier::{quote_leg_at_block, VerifiedSwapLeg};
use crate::pool_state::{PoolProtocol, ProtocolPoolState, TickMapCompleteness};
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, U512};
use alloy::providers::Provider;
use alloy::transports::Transport;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const MIN_TICK: i32 = -887272;
pub const MAX_TICK: i32 = 887272;
pub const MIN_SQRT_RATIO: u128 = 4295128739;
const MAX_SQRT_RATIO_STR: &str = "1461446703485210103287273052203988822378723970342";
const Q96_U128: u128 = 1u128 << 96;
const FEE_DENOMINATOR_PIPS: u128 = 1_000_000;
const V2_FEE_DENOMINATOR_BPS: u128 = 10_000;
const WAD_U128: u128 = 1_000_000_000_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPoolParams {
    pub token0: Address,
    pub token1: Address,
    pub decimals0: u8,
    pub decimals1: u8,
    /// For V2 protocols: fee in bps (e.g., 30 for UniswapV2/AeroV2 volatile, 5 for AeroV2 stable).
    /// For CL protocols: fee in pips (1e-6, e.g., 100, 500, 3000, 10000).
    pub fee_bps_or_pips: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalQuoteResult {
    pub amount_out: u128,
    pub ticks_crossed: u32,
    pub sqrt_price_x96_after: Option<U256>,
    pub tick_after: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalQuoteParityReport {
    pub block_number: u64,
    pub block_hash: B256,
    pub pool: Address,
    pub protocol: PoolProtocol,
    pub zero_for_one: bool,
    pub amount_in: u128,
    pub local_amount_out: u128,
    pub rpc_amount_out: u128,
    pub abs_diff_wei: u128,
    /// Absolute difference in 0.01 bps units (10_000 * 100 = 100%).
    pub diff_bps_x100: u128,
    pub exact_match: bool,
    pub ticks_crossed: u32,
}

pub fn compare_local_vs_rpc_quote(
    block_number: u64,
    block_hash: B256,
    pool: Address,
    protocol: PoolProtocol,
    zero_for_one: bool,
    amount_in: u128,
    local: &LocalQuoteResult,
    rpc_amount_out: u128,
) -> LocalQuoteParityReport {
    let abs_diff_wei = local.amount_out.abs_diff(rpc_amount_out);
    let diff_bps_x100 = if rpc_amount_out == 0 {
        if abs_diff_wei == 0 {
            0
        } else {
            u128::MAX
        }
    } else {
        let num = U256::from(abs_diff_wei) * U256::from(1_000_000u128);
        let q = num / U256::from(rpc_amount_out);
        u128::try_from(q).unwrap_or(u128::MAX)
    };

    LocalQuoteParityReport {
        block_number,
        block_hash,
        pool,
        protocol,
        zero_for_one,
        amount_in,
        local_amount_out: local.amount_out,
        rpc_amount_out,
        abs_diff_wei,
        diff_bps_x100,
        exact_match: abs_diff_wei == 0,
        ticks_crossed: local.ticks_crossed,
    }
}

pub async fn validate_local_quote_against_rpc<P, T>(
    provider: &P,
    leg: &VerifiedSwapLeg,
    state: &ProtocolPoolState,
    params: &LocalPoolParams,
    token_in: Address,
    token_out: Address,
    amount_in: u128,
    block_number: u64,
    block_hash: B256,
) -> Result<LocalQuoteParityReport>
where
    P: Provider<T>,
    T: Transport + Clone,
{
    let zero_for_one = if token_in == params.token0 && token_out == params.token1 {
        true
    } else if token_in == params.token1 && token_out == params.token0 {
        false
    } else {
        bail!(
            "Token pair ({token_in:?}, {token_out:?}) does not match pool ({:?}, {:?})",
            params.token0,
            params.token1
        );
    };

    let local = quote_pool_local(state, params, zero_for_one, amount_in)?;
    let rpc_out = quote_leg_at_block(
        provider,
        leg,
        token_in,
        token_out,
        amount_in,
        BlockId::Hash(block_hash.into()),
    )
    .await?;

    Ok(compare_local_vs_rpc_quote(
        block_number,
        block_hash,
        leg.pool,
        leg.protocol,
        zero_for_one,
        amount_in,
        &local,
        rpc_out,
    ))
}

/// Unified prefilter-only local quote across all supported CRYP DEX protocols.
/// Fails closed on incomplete CL tick maps, tick-window boundary exceedance,
/// invalid parameters, or arithmetic overflow.
pub fn quote_pool_local(
    state: &ProtocolPoolState,
    params: &LocalPoolParams,
    zero_for_one: bool,
    amount_in: u128,
) -> Result<LocalQuoteResult> {
    if amount_in == 0 {
        bail!("amount_in must be positive");
    }
    match state {
        ProtocolPoolState::UniswapV2 {
            reserve0, reserve1, ..
        } => {
            let (rin, rout) = if zero_for_one {
                (*reserve0, *reserve1)
            } else {
                (*reserve1, *reserve0)
            };
            let out = quote_v2_constant_product(rin, rout, amount_in, params.fee_bps_or_pips)?;
            Ok(LocalQuoteResult {
                amount_out: out,
                ticks_crossed: 0,
                sqrt_price_x96_after: None,
                tick_after: None,
            })
        }
        ProtocolPoolState::AerodromeV2 {
            reserve0,
            reserve1,
            stable,
            ..
        } => {
            let out = quote_aerodrome_v2_out(
                *reserve0,
                *reserve1,
                *stable,
                params.decimals0,
                params.decimals1,
                params.fee_bps_or_pips,
                zero_for_one,
                amount_in,
            )?;
            Ok(LocalQuoteResult {
                amount_out: out,
                ticks_crossed: 0,
                sqrt_price_x96_after: None,
                tick_after: None,
            })
        }
        ProtocolPoolState::UniswapV3 {
            sqrt_price_x96,
            tick,
            liquidity,
            tick_spacing,
            tick_completeness,
            ticks,
        }
        | ProtocolPoolState::AerodromeCL {
            sqrt_price_x96,
            tick,
            liquidity,
            tick_spacing,
            tick_completeness,
            ticks,
        } => quote_cl_exact_input_single(
            *sqrt_price_x96,
            *tick,
            *liquidity,
            *tick_spacing,
            params.fee_bps_or_pips,
            tick_completeness,
            ticks,
            zero_for_one,
            amount_in,
        ),
    }
}

pub fn quote_v2_constant_product(
    reserve_in: u128,
    reserve_out: u128,
    amount_in: u128,
    fee_bps: u32,
) -> Result<u128> {
    if amount_in == 0 || reserve_in == 0 || reserve_out == 0 {
        return Ok(0);
    }
    if u128::from(fee_bps) >= V2_FEE_DENOMINATOR_BPS {
        bail!("Invalid V2 fee_bps {fee_bps} >= {V2_FEE_DENOMINATOR_BPS}");
    }
    let fee_factor = U256::from(V2_FEE_DENOMINATOR_BPS - u128::from(fee_bps));
    let amount_in_with_fee = U256::from(amount_in) * fee_factor;
    let numerator = amount_in_with_fee * U256::from(reserve_out);
    let denominator =
        U256::from(reserve_in) * U256::from(V2_FEE_DENOMINATOR_BPS) + amount_in_with_fee;
    if denominator.is_zero() {
        return Ok(0);
    }
    let out = numerator / denominator;
    u128::try_from(out).map_err(|_| anyhow::anyhow!("V2 quote output overflows u128"))
}

/// Aerodrome V2 (Solidly fork) exact-input local quoter for both volatile (`x*y=k`)
/// and stable (`x^3*y + y^3*x = k`, 1e18 normalized) pools.
#[allow(clippy::too_many_arguments)]
pub fn quote_aerodrome_v2_out(
    reserve0: u128,
    reserve1: u128,
    stable: bool,
    decimals0: u8,
    decimals1: u8,
    fee_bps: u32,
    zero_for_one: bool,
    amount_in: u128,
) -> Result<u128> {
    if amount_in == 0 {
        bail!("amount_in must be positive");
    }
    if reserve0 == 0 || reserve1 == 0 {
        return Ok(0);
    }
    if u128::from(fee_bps) >= V2_FEE_DENOMINATOR_BPS {
        bail!("Invalid AerodromeV2 fee_bps {fee_bps} >= {V2_FEE_DENOMINATOR_BPS}");
    }
    if decimals0 > 36 || decimals1 > 36 {
        bail!("Unsupported token decimals ({decimals0}, {decimals1})");
    }

    // AerodromeV2 Pair.getAmountOut deducts fee first: amountIn -= (amountIn * fee) / 10000
    let fee_deducted =
        (U256::from(amount_in) * U256::from(fee_bps)) / U256::from(V2_FEE_DENOMINATOR_BPS);
    let amount_in_after_fee = U256::from(amount_in) - fee_deducted;
    if amount_in_after_fee.is_zero() {
        return Ok(0);
    }

    if !stable {
        let (rin, rout) = if zero_for_one {
            (U256::from(reserve0), U256::from(reserve1))
        } else {
            (U256::from(reserve1), U256::from(reserve0))
        };
        let out = (amount_in_after_fee * rout) / (rin + amount_in_after_fee);
        return u128::try_from(out)
            .map_err(|_| anyhow::anyhow!("AerodromeV2 volatile output overflows u128"));
    }

    // Stable curve: x^3 * y + y^3 * x >= k (1e18 normalized)
    let scale0 = U256::from(10u128).pow(U256::from(decimals0));
    let scale1 = U256::from(10u128).pow(U256::from(decimals1));
    let wad = U256::from(WAD_U128);

    let r0_norm = (U256::from(reserve0) * wad) / scale0;
    let r1_norm = (U256::from(reserve1) * wad) / scale1;
    if r0_norm.is_zero() || r1_norm.is_zero() {
        return Ok(0);
    }
    let xy = solidly_k(r0_norm, r1_norm);
    let (reserve_a, reserve_b, scale_in, scale_out) = if zero_for_one {
        (r0_norm, r1_norm, scale0, scale1)
    } else {
        (r1_norm, r0_norm, scale1, scale0)
    };

    let amount_in_norm = (amount_in_after_fee * wad) / scale_in;
    if amount_in_norm.is_zero() {
        return Ok(0);
    }
    let y_after = solidly_get_y(amount_in_norm + reserve_a, xy, reserve_b)?;
    if y_after >= reserve_b {
        return Ok(0);
    }
    let dy_norm = reserve_b - y_after;
    let out = (dy_norm * scale_out) / wad;
    u128::try_from(out).map_err(|_| anyhow::anyhow!("AerodromeV2 stable output overflows u128"))
}

fn solidly_k(x: U256, y: U256) -> U256 {
    let wad = U256::from(WAD_U128);
    let _a = (x * y) / wad;
    let _b = ((x * x) / wad) + ((y * y) / wad);
    (_a * _b) / wad
}

fn solidly_f(x0: U256, y: U256) -> U256 {
    let wad = U256::from(WAD_U128);
    let _a = (x0 * y) / wad;
    let _b = ((x0 * x0) / wad) + ((y * y) / wad);
    (_a * _b) / wad
}

fn solidly_d(x0: U256, y: U256) -> U256 {
    let wad = U256::from(WAD_U128);
    let term1 = (U256::from(3u64) * x0 * ((y * y) / wad)) / wad;
    let term2 = (((x0 * x0) / wad) * x0) / wad;
    term1 + term2
}

fn solidly_get_y(x0: U256, xy: U256, mut y: U256) -> Result<U256> {
    for _ in 0..255 {
        let y_prev = y;
        let k = solidly_f(x0, y);
        let d = solidly_d(x0, y);
        if d.is_zero() {
            return Ok(U256::ZERO);
        }
        if k < xy {
            let dy = ((xy - k) * U256::from(WAD_U128)) / d;
            y = y + dy;
        } else {
            let dy = ((k - xy) * U256::from(WAD_U128)) / d;
            y = y.saturating_sub(dy);
        }
        if y > y_prev {
            if y - y_prev <= U256::from(1u64) {
                return Ok(y);
            }
        } else if y_prev - y <= U256::from(1u64) {
            return Ok(y);
        }
    }
    Ok(y)
}

/// Exact-input concentrated-liquidity swap simulator for Uniswap V3 and Aerodrome Slipstream CL.
/// Fails closed if `tick_completeness` is not `Complete` or if the swap reaches/exceeds the
/// loaded `[word_min, word_max]` tick-bitmap window before consuming `amount_in`.
#[allow(clippy::too_many_arguments)]
pub fn quote_cl_exact_input_single(
    mut sqrt_price_x96: U256,
    mut tick: i32,
    mut liquidity: u128,
    tick_spacing: i32,
    fee_pips: u32,
    tick_completeness: &TickMapCompleteness,
    ticks: &std::collections::BTreeMap<i32, crate::pool_state::TickLiquidityState>,
    zero_for_one: bool,
    amount_in: u128,
) -> Result<LocalQuoteResult> {
    if amount_in == 0 {
        bail!("amount_in must be positive");
    }
    if tick_spacing <= 0 {
        bail!("Invalid tick_spacing {tick_spacing}");
    }
    if u128::from(fee_pips) >= FEE_DENOMINATOR_PIPS {
        bail!("Invalid CL fee_pips {fee_pips} >= {FEE_DENOMINATOR_PIPS}");
    }
    let (word_min, word_max) = match tick_completeness {
        TickMapCompleteness::Complete {
            word_min, word_max, ..
        } => (*word_min, *word_max),
        TickMapCompleteness::Incomplete { reason } => {
            bail!("Fail-closed: CL tick map is incomplete: {reason}");
        }
    };

    let min_sqrt_ratio = U256::from(MIN_SQRT_RATIO);
    let max_sqrt_ratio = U256::from_str_radix(MAX_SQRT_RATIO_STR, 10)?;
    if sqrt_price_x96 < min_sqrt_ratio || sqrt_price_x96 >= max_sqrt_ratio {
        bail!("sqrt_price_x96 out of valid TickMath bounds");
    }

    // Exact inclusive tick bounds covered by bitmap words [word_min, word_max]
    let min_covered_tick = (i32::from(word_min) * 256 * tick_spacing).max(MIN_TICK);
    let max_covered_tick = ((i32::from(word_max) * 256 + 255) * tick_spacing).min(MAX_TICK);

    let mut amount_remaining = U256::from(amount_in);
    let mut amount_out_total = U256::ZERO;
    let mut ticks_crossed: u32 = 0;

    while !amount_remaining.is_zero() {
        let compressed = tick.div_euclid(tick_spacing);
        let (next_tick, next_tick_initialized, next_tick_info) = if zero_for_one {
            let word_pos = compressed >> 8;
            let min_word_tick = ((word_pos << 8) * tick_spacing).max(MIN_TICK);
            if min_word_tick < min_covered_tick {
                bail!(
                    "Fail-closed: CL swap exhausted loaded tick window [{min_covered_tick}, {max_covered_tick}] at tick {tick} (zero_for_one={zero_for_one})"
                );
            }
            match ticks
                .range(min_word_tick..=tick)
                .next_back()
                .map(|(&t, &info)| (t, info))
            {
                Some((t, info)) => (t, true, info),
                None => (
                    min_word_tick,
                    false,
                    crate::pool_state::TickLiquidityState::default(),
                ),
            }
        } else {
            let compressed_next = compressed + 1;
            let word_pos = compressed_next >> 8;
            let max_word_tick = (((word_pos << 8) + 255) * tick_spacing).min(MAX_TICK);
            if max_word_tick > max_covered_tick {
                bail!(
                    "Fail-closed: CL swap exhausted loaded tick window [{min_covered_tick}, {max_covered_tick}] at tick {tick} (zero_for_one={zero_for_one})"
                );
            }
            match ticks
                .range((tick + 1)..=max_word_tick)
                .next()
                .map(|(&t, &info)| (t, info))
            {
                Some((t, info)) => (t, true, info),
                None => (
                    max_word_tick,
                    false,
                    crate::pool_state::TickLiquidityState::default(),
                ),
            }
        };

        let sqrt_price_next = get_sqrt_ratio_at_tick(next_tick)?;
        let fee_comp = U256::from(FEE_DENOMINATOR_PIPS - u128::from(fee_pips));
        let fee_den = U256::from(FEE_DENOMINATOR_PIPS);
        let amount_remaining_less_fee = (amount_remaining * fee_comp) / fee_den;

        let step_amount_in = if liquidity == 0 {
            U256::ZERO
        } else if zero_for_one {
            get_amount_0_delta(sqrt_price_next, sqrt_price_x96, liquidity, true)?
        } else {
            get_amount_1_delta(sqrt_price_x96, sqrt_price_next, liquidity, true)?
        };

        let (sqrt_price_after_step, exact_in, step_fee, step_reached_target) =
            if amount_remaining_less_fee >= step_amount_in {
                let fee_amt = if step_amount_in.is_zero() {
                    U256::ZERO
                } else {
                    mul_div_rounding_up(step_amount_in, U256::from(fee_pips), fee_comp)?
                };
                (sqrt_price_next, step_amount_in, fee_amt, true)
            } else {
                let next_p = get_next_sqrt_price_from_input(
                    sqrt_price_x96,
                    liquidity,
                    amount_remaining_less_fee,
                    zero_for_one,
                )?;
                let exact_in_actual = if zero_for_one {
                    get_amount_0_delta(next_p, sqrt_price_x96, liquidity, true)?
                } else {
                    get_amount_1_delta(sqrt_price_x96, next_p, liquidity, true)?
                };
                let fee_amt = amount_remaining.saturating_sub(exact_in_actual);
                (next_p, exact_in_actual, fee_amt, next_p == sqrt_price_next)
            };

        let step_amount_out = if liquidity == 0 || sqrt_price_after_step == sqrt_price_x96 {
            U256::ZERO
        } else if zero_for_one {
            get_amount_1_delta(sqrt_price_after_step, sqrt_price_x96, liquidity, false)?
        } else {
            get_amount_0_delta(sqrt_price_x96, sqrt_price_after_step, liquidity, false)?
        };

        amount_out_total += step_amount_out;
        amount_remaining = amount_remaining.saturating_sub(exact_in + step_fee);
        sqrt_price_x96 = sqrt_price_after_step;

        if step_reached_target {
            if next_tick_initialized {
                ticks_crossed = ticks_crossed.saturating_add(1);
                let liq_net = next_tick_info.liquidity_net;
                let signed_delta = if zero_for_one { -liq_net } else { liq_net };
                liquidity = apply_liquidity_delta(liquidity, signed_delta)?;
            }
            tick = if zero_for_one {
                next_tick - 1
            } else {
                next_tick
            };
        } else {
            tick = get_tick_at_sqrt_ratio(sqrt_price_x96)?;
            break;
        }
    }

    let amount_out = u128::try_from(amount_out_total)
        .map_err(|_| anyhow::anyhow!("CL quote output overflows u128"))?;
    Ok(LocalQuoteResult {
        amount_out,
        ticks_crossed,
        sqrt_price_x96_after: Some(sqrt_price_x96),
        tick_after: Some(tick),
    })
}

fn apply_liquidity_delta(liquidity: u128, delta: i128) -> Result<u128> {
    if delta >= 0 {
        liquidity
            .checked_add(delta as u128)
            .ok_or_else(|| anyhow::anyhow!("CL liquidity overflow"))
    } else {
        liquidity
            .checked_sub(delta.unsigned_abs())
            .ok_or_else(|| anyhow::anyhow!("CL liquidity underflow"))
    }
}

fn u512_to_u256(val: U512, err_msg: &'static str) -> Result<U256> {
    if val.bit_len() > 256 {
        bail!("{err_msg}");
    }
    let limbs = val.as_limbs();
    Ok(U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]]))
}

fn mul_div(a: U256, b: U256, denominator: U256) -> Result<U256> {
    if denominator.is_zero() {
        bail!("Division by zero in mul_div");
    }
    let prod = U512::from(a) * U512::from(b);
    let q = prod / U512::from(denominator);
    u512_to_u256(q, "mul_div result overflows U256")
}

fn mul_div_rounding_up(a: U256, b: U256, denominator: U256) -> Result<U256> {
    if denominator.is_zero() {
        bail!("Division by zero in mul_div_rounding_up");
    }
    let prod = U512::from(a) * U512::from(b);
    let den = U512::from(denominator);
    let mut q = prod / den;
    if !(prod % den).is_zero() {
        q += U512::from(1u64);
    }
    u512_to_u256(q, "mul_div_rounding_up result overflows U256")
}

fn get_amount_0_delta(sqrt_a: U256, sqrt_b: U256, liquidity: u128, round_up: bool) -> Result<U256> {
    let (sa, sb) = if sqrt_a > sqrt_b {
        (sqrt_b, sqrt_a)
    } else {
        (sqrt_a, sqrt_b)
    };
    if sa.is_zero() {
        bail!("sqrt_ratio_a cannot be zero");
    }
    let num1 = U256::from(liquidity) << 96;
    let num2 = sb - sa;
    if round_up {
        let first = mul_div_rounding_up(num1, num2, sb)?;
        Ok((first + sa - U256::from(1u64)) / sa)
    } else {
        Ok(mul_div(num1, num2, sb)? / sa)
    }
}

fn get_amount_1_delta(sqrt_a: U256, sqrt_b: U256, liquidity: u128, round_up: bool) -> Result<U256> {
    let (sa, sb) = if sqrt_a > sqrt_b {
        (sqrt_b, sqrt_a)
    } else {
        (sqrt_a, sqrt_b)
    };
    let q96 = U256::from(Q96_U128);
    if round_up {
        mul_div_rounding_up(U256::from(liquidity), sb - sa, q96)
    } else {
        mul_div(U256::from(liquidity), sb - sa, q96)
    }
}

fn get_next_sqrt_price_from_input(
    sqrt_p_x96: U256,
    liquidity: u128,
    amount_in: U256,
    zero_for_one: bool,
) -> Result<U256> {
    if sqrt_p_x96.is_zero() || liquidity == 0 {
        bail!("Invalid state for get_next_sqrt_price_from_input");
    }
    if amount_in.is_zero() {
        return Ok(sqrt_p_x96);
    }
    if zero_for_one {
        let num1 = U256::from(liquidity) << 96;
        let product = U512::from(amount_in) * U512::from(sqrt_p_x96);
        let denom = U512::from(num1) + product;
        let res = (U512::from(num1) * U512::from(sqrt_p_x96) + denom - U512::from(1u64)) / denom;
        u512_to_u256(res, "sqrt_price overflow")
    } else {
        let quotient = (amount_in << 96) / U256::from(liquidity);
        Ok(sqrt_p_x96 + quotient)
    }
}

/// Exact Uniswap V3 `TickMath.getSqrtRatioAtTick`.
pub fn get_sqrt_ratio_at_tick(tick: i32) -> Result<U256> {
    let abs_tick = tick.unsigned_abs();
    if abs_tick > MAX_TICK as u32 {
        bail!("Tick {tick} out of bounds");
    }

    let mut ratio: U256 = if (abs_tick & 0x1) != 0 {
        U256::from_str_radix("fffcb933bd6fad37aa2d162d1a594001", 16)?
    } else {
        U256::from(1u64) << 128
    };

    const FACTORS: [(u32, &str); 19] = [
        (0x2, "fff97272373d413259a46990580e213a"),
        (0x4, "fff2e50f5f656932ef12357cf3c7fdcc"),
        (0x8, "ffe5caca7e10e4e61c3624eaa0941cd0"),
        (0x10, "ffcb9843d60f6159c9db58835c926644"),
        (0x20, "ff973b41fa98c081472e6896dfb254c0"),
        (0x40, "ff2ea16466c96a3843ec78b326b52861"),
        (0x80, "fe5dee046a99a2a811c461f1969c3053"),
        (0x100, "fcbe86c7900a88aedcffc83b479aa3a4"),
        (0x200, "f987a7253ac413176f2b074cf7815e54"),
        (0x400, "f3392b0822b70005940c7a398e4b70f3"),
        (0x800, "e7159475a2c29b7443b29c7fa6e889d9"),
        (0x1000, "d097f3bdfd2022b8845ad8f792aa5825"),
        (0x2000, "a9f746462d870fdf8a65dc1f90e061e5"),
        (0x4000, "70d869a156d2a1b890bb3df62baf32f7"),
        (0x8000, "31be135f97d08fd981231505542fcfa6"),
        (0x10000, "9aa508b5b7a84e1c677de54f3e99bc9"),
        (0x20000, "5d6af8dedb81196699c329225ee604"),
        (0x40000, "2216e584f5fa1ea926041bedfe98"),
        (0x80000, "48a170391f7dc42444e8fa2"),
    ];

    for (mask, hex) in FACTORS {
        if (abs_tick & mask) != 0 {
            let factor = U256::from_str_radix(hex, 16)?;
            ratio = (ratio * factor) >> 128;
        }
    }

    if tick > 0 {
        ratio = U256::MAX / ratio;
    }

    let rem: U256 = ratio % (U256::from(1u64) << 32);
    let mut sqrt_price = ratio >> 32;
    if !rem.is_zero() {
        sqrt_price += U256::from(1u64);
    }
    Ok(sqrt_price)
}

/// Binary-searches `get_sqrt_ratio_at_tick` over `[MIN_TICK, MAX_TICK]` for exact `TickMath.getTickAtSqrtRatio` parity.
pub fn get_tick_at_sqrt_ratio(sqrt_price_x96: U256) -> Result<i32> {
    let min_sqrt_ratio = U256::from(MIN_SQRT_RATIO);
    let max_sqrt_ratio = U256::from_str_radix(MAX_SQRT_RATIO_STR, 10)?;
    if sqrt_price_x96 < min_sqrt_ratio || sqrt_price_x96 >= max_sqrt_ratio {
        bail!("sqrt_price_x96 out of valid TickMath bounds");
    }
    let mut lo = MIN_TICK;
    let mut hi = MAX_TICK;
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if get_sqrt_ratio_at_tick(mid)? <= sqrt_price_x96 {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Ok(lo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool_state::TickLiquidityState;
    use std::collections::BTreeMap;

    #[test]
    fn test_aerodrome_v2_volatile_both_directions_and_fee() {
        let r0 = 1_000_000_000_000_000_000_000u128; // 1000 token0
        let r1 = 3_000_000_000_000u128; // 3M token1 (6 dec)
        let out_01 =
            quote_aerodrome_v2_out(r0, r1, false, 18, 6, 30, true, 10_000_000_000_000_000_000)
                .expect("0->1 volatile");
        assert!(out_01 > 0 && out_01 < r1);

        let out_10 = quote_aerodrome_v2_out(r0, r1, false, 18, 6, 30, false, 30_000_000_000)
            .expect("1->0 volatile");
        assert!(out_10 > 0 && out_10 < r0);

        // Zero reserve returns 0
        assert_eq!(
            quote_aerodrome_v2_out(0, r1, false, 18, 6, 30, true, 1_000).unwrap(),
            0
        );
        // Invalid fee fails closed
        assert!(quote_aerodrome_v2_out(r0, r1, false, 18, 6, 10_000, true, 1_000).is_err());
    }

    #[test]
    fn test_aerodrome_v2_stable_curve_symmetry_and_decimals() {
        let r0 = 1_000_000_000_000u128; // 1,000,000 USDC (6 dec)
        let r1 = 1_000_000_000_000_000_000_000_000u128; // 1,000,000 DAI (18 dec)
        let out_01 = quote_aerodrome_v2_out(r0, r1, true, 6, 18, 5, true, 1_000_000_000) // 1,000 USDC
            .expect("stable 0->1");
        // Near 1:1 minus 5 bps fee (~999.5e18)
        assert!(out_01 > 999_000_000_000_000_000_000 && out_01 < 1_000_000_000_000_000_000_000);

        let out_10 =
            quote_aerodrome_v2_out(r0, r1, true, 6, 18, 5, false, 1_000_000_000_000_000_000_000)
                .expect("stable 1->0");
        assert!(out_10 > 999_000_000 && out_10 < 1_000_000_000);
    }

    #[test]
    fn test_cl_single_tick_multi_tick_and_fail_closed_boundaries() {
        let tick_spacing = 10;
        let current_tick = 5;
        let sqrt_p = get_sqrt_ratio_at_tick(current_tick).unwrap();
        let mut ticks = BTreeMap::new();
        ticks.insert(
            -10,
            TickLiquidityState {
                liquidity_gross: 1_000_000_000_000_000_000,
                liquidity_net: 1_000_000_000_000_000_000,
            },
        );
        ticks.insert(
            10,
            TickLiquidityState {
                liquidity_gross: 1_000_000_000_000_000_000,
                liquidity_net: 500_000_000_000_000_000,
            },
        );
        ticks.insert(
            20,
            TickLiquidityState {
                liquidity_gross: 500_000_000_000_000_000,
                liquidity_net: -1_500_000_000_000_000_000,
            },
        );

        let complete = TickMapCompleteness::Complete {
            word_min: -1,
            word_max: 0,
            initialized_ticks: ticks.len(),
        };

        // Single tick (small input, no crossing)
        let small = quote_cl_exact_input_single(
            sqrt_p,
            current_tick,
            1_000_000_000_000_000_000,
            tick_spacing,
            500,
            &complete,
            &ticks,
            false,
            1_000_000_000_000,
        )
        .expect("single tick 1->0");
        assert_eq!(small.ticks_crossed, 0);
        assert!(small.amount_out > 0);

        // Multi-tick crossing 1->0 (crosses tick 10 into [10, 20))
        let multi = quote_cl_exact_input_single(
            sqrt_p,
            current_tick,
            1_000_000_000_000_000_000,
            tick_spacing,
            500,
            &complete,
            &ticks,
            false,
            1_000_000_000_000_000,
        )
        .expect("multi-tick 1->0");
        assert_eq!(multi.ticks_crossed, 1);
        assert!(multi.tick_after.unwrap() >= 10);

        // Exceeding loaded tick window fails closed
        let boundary_err = quote_cl_exact_input_single(
            sqrt_p,
            current_tick,
            1_000_000_000_000_000_000,
            tick_spacing,
            500,
            &complete,
            &ticks,
            false,
            1_000_000_000_000_000_000_000,
        );
        assert!(boundary_err.is_err());

        // Incomplete tick map fails closed
        let incomplete = TickMapCompleteness::Incomplete {
            reason: "rpc timeout".to_string(),
        };
        assert!(quote_cl_exact_input_single(
            sqrt_p,
            current_tick,
            1_000_000_000_000_000_000,
            tick_spacing,
            500,
            &incomplete,
            &ticks,
            true,
            1_000_000,
        )
        .is_err());
    }

    #[test]
    fn test_parity_report_calculation() {
        let local = LocalQuoteResult {
            amount_out: 1_000_000,
            ticks_crossed: 1,
            sqrt_price_x96_after: None,
            tick_after: None,
        };
        let report = compare_local_vs_rpc_quote(
            100,
            B256::ZERO,
            Address::ZERO,
            PoolProtocol::UniswapV3,
            true,
            500,
            &local,
            1_000_100,
        );
        assert!(!report.exact_match);
        assert_eq!(report.abs_diff_wei, 100);
        assert_eq!(report.diff_bps_x100, 99); // ~1 bps
    }

    #[test]
    fn test_cl_uninitialized_word_boundary_exact_wei_parity_regression() {
        // Exact block 75586649 state for Aerodrome CL 0xdbc6998296caa1652a810dc8d3baf4a8294330f1 (ts=1, fee=80).
        // Swapping 100_000_000 USDC -> WETH moves from tick -202690 (word -792) to -202380 (word -791)
        // across the uninitialized word boundary -202497, with 0 initialized ticks crossed.
        let sqrt_p0 = U256::from_str_radix("3146020186666956060915410", 10).unwrap();
        let expected_sqrt_p_after = U256::from_str_radix("3194925890288236235066547", 10).unwrap();
        let ticks = BTreeMap::new();
        let completeness = TickMapCompleteness::Complete {
            word_min: -792,
            word_max: -791,
            initialized_ticks: 0,
        };
        let res = quote_cl_exact_input_single(
            sqrt_p0,
            -202690,
            161_988_924_221_444,
            1,
            80,
            &completeness,
            &ticks,
            false,
            100_000_000,
        )
        .expect("word-boundary CL quote");
        assert_eq!(res.ticks_crossed, 0);
        assert_eq!(res.amount_out, 62_445_640_276_800_013);
        assert_eq!(res.sqrt_price_x96_after, Some(expected_sqrt_p_after));
    }

    #[test]
    fn test_dynamic_fee_change_flips_gross_profitability_regression() {
        // Exact block 75828573 state for Aerodrome CL 0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59 (ts=100).
        // Loan = 10_000_000_000_000_000 wei, leg1 output = 15_847_384 USDC.
        // Using stale baseline fee=115 yields > loan (false positive);
        // using actual historical fee=146 yields < loan (exact RPC parity, non-positive gross).
        let sqrt_p0 = U256::from_str_radix("3153770641438326638247936", 10).unwrap();
        let loan = 10_000_000_000_000_000u128;
        let leg1_out_usdc = 15_847_384u128;
        let ticks = BTreeMap::new();
        let completeness = TickMapCompleteness::Complete {
            word_min: -8,
            word_max: -8,
            initialized_ticks: 0,
        };

        let stale_fee = quote_cl_exact_input_single(
            sqrt_p0,
            -202640,
            171_645_809_462_201_402,
            100,
            115,
            &completeness,
            &ticks,
            false,
            leg1_out_usdc,
        )
        .expect("stale fee quote");
        assert!(stale_fee.amount_out > loan);

        let actual_fee = quote_cl_exact_input_single(
            sqrt_p0,
            -202640,
            171_645_809_462_201_402,
            100,
            146,
            &completeness,
            &ticks,
            false,
            leg1_out_usdc,
        )
        .expect("actual historical fee quote");
        assert_eq!(actual_fee.amount_out, 9_999_818_339_062_514);
        assert!(actual_fee.amount_out < loan);
    }
}
