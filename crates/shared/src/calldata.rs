use alloy::primitives::{aliases::I24, Address, Bytes, U256};
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::{anyhow, Result};

use crate::types::SwapLegSpec;

sol! {
    #[sol(rpc)]
    interface IFlashArbExecutor {
        struct SwapLeg {
            uint8 kind;
            address router;
            address factory;
            int24 feeOrTickSpacing;
            bool stable;
        }

        function executeArbitrageMulti(
            address _asset,
            uint256 _amount,
            SwapLeg calldata _leg1,
            SwapLeg calldata _leg2,
            address _tokenOut,
            uint256 _minOnChainProfit
        ) external;
    }
}

/// Converts a `SwapLegSpec` into the Solidity `IFlashArbExecutor::SwapLeg` tuple,
/// explicitly rejecting any `fee_or_tick_spacing` outside signed 24-bit integer bounds.
pub fn try_to_sol_leg(leg: SwapLegSpec) -> Result<IFlashArbExecutor::SwapLeg> {
    let fee_or_tick_spacing = I24::try_from(leg.fee_or_tick_spacing).map_err(|_| {
        anyhow!(
            "fee_or_tick_spacing={} out of int24 range [-8388608, 8388607]",
            leg.fee_or_tick_spacing
        )
    })?;
    Ok(IFlashArbExecutor::SwapLeg {
        kind: leg.kind as u8,
        router: leg.router,
        factory: leg.factory,
        feeOrTickSpacing: fee_or_tick_spacing,
        stable: leg.stable,
    })
}

/// Computes `_minOnChainProfit` from configured `flash_loan_fee_bps`, `min_net_profit_inr`, and `eth_inr_rate`
/// using the exact simulator formula.
pub fn compute_min_onchain_profit(
    loan_wei: u128,
    flash_loan_fee_bps: u128,
    min_net_profit_inr: f64,
    eth_inr_rate: f64,
) -> Result<U256> {
    if !eth_inr_rate.is_finite() || eth_inr_rate <= 0.0 {
        return Err(anyhow!("Invalid eth_inr_rate={eth_inr_rate}"));
    }
    if !min_net_profit_inr.is_finite() || min_net_profit_inr < 0.0 {
        return Err(anyhow!("Invalid min_net_profit_inr={min_net_profit_inr}"));
    }
    let flash_fee_wei = (loan_wei.saturating_mul(flash_loan_fee_bps)) / 10_000;
    let min_profit_wei_approx = ((min_net_profit_inr / eth_inr_rate) * 1e18_f64) as u128;
    Ok(U256::from(flash_fee_wei.saturating_add(min_profit_wei_approx)))
}

/// Computes `_minOnChainProfit` from an on-chain Balancer `1e18` fixed-point flash-loan fee percentage,
/// `min_net_profit_inr`, and `eth_inr_rate`.
pub fn compute_min_onchain_profit_from_pct(
    loan_wei: u128,
    flash_fee_pct_1e18: U256,
    min_net_profit_inr: f64,
    eth_inr_rate: f64,
) -> Result<U256> {
    if !eth_inr_rate.is_finite() || eth_inr_rate <= 0.0 {
        return Err(anyhow!("Invalid eth_inr_rate={eth_inr_rate}"));
    }
    if !min_net_profit_inr.is_finite() || min_net_profit_inr < 0.0 {
        return Err(anyhow!("Invalid min_net_profit_inr={min_net_profit_inr}"));
    }
    let denom = U256::from(1_000_000_000_000_000_000_u128);
    let flash_fee_wei: u128 = (U256::from(loan_wei).saturating_mul(flash_fee_pct_1e18) / denom)
        .try_into()
        .map_err(|_| anyhow!("flash_fee_wei overflow"))?;
    let min_profit_wei_approx = ((min_net_profit_inr / eth_inr_rate) * 1e18_f64) as u128;
    Ok(U256::from(flash_fee_wei.saturating_add(min_profit_wei_approx)))
}

/// Encodes `executeArbitrageMulti` calldata using the canonical ABI and strict `int24` validation.
pub fn encode_execute_arbitrage_multi(
    base_token: Address,
    loan_wei: u128,
    leg1: SwapLegSpec,
    leg2: SwapLegSpec,
    quote_token: Address,
    min_onchain_profit: U256,
) -> Result<Bytes> {
    let sol_leg1 = try_to_sol_leg(leg1)?;
    let sol_leg2 = try_to_sol_leg(leg2)?;
    let call = IFlashArbExecutor::executeArbitrageMultiCall {
        _asset: base_token,
        _amount: U256::from(loan_wei),
        _leg1: sol_leg1,
        _leg2: sol_leg2,
        _tokenOut: quote_token,
        _minOnChainProfit: min_onchain_profit,
    };
    Ok(Bytes::from(call.abi_encode()))
}
