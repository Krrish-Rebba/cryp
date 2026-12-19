/// Exact Indian VDA Tax & Profitability Equations from `flash_loan_arbitrage_hydrogen_spec.json`
///
/// - `effective_tax_rate`: 0.312 (30% flat VDA tax + 4% Health & Education Cess)
/// - Non-deductible costs: gas fees, DEX liquidity pool swap fees, flash loan protocol fees
/// - `tds_rate`: 0.01 (1% TDS, INR 50,000 annual turnover threshold)

pub const EFFECTIVE_TAX_RATE: f64 = 0.312;
pub const POST_TAX_RETENTION: f64 = 1.0 - EFFECTIVE_TAX_RATE; // 0.688
pub const TDS_RATE: f64 = 0.01;
pub const TDS_ANNUAL_THRESHOLD_INR: f64 = 50_000.0;
pub const PHASE_1_MIN_NET_PROFIT_INR: f64 = 85.0;

#[derive(Debug, Clone, PartialEq)]
pub struct InrTaxEvaluation {
    pub acquisition_cost_inr: f64,
    pub output_value_inr: f64,
    pub gross_gain_inr: f64,
    pub tax_liability_inr: f64,
    pub gas_cost_inr: f64,
    pub dex_fees_inr: f64,
    pub flash_loan_fee_inr: f64,
    pub true_net_profit_inr: f64,
    pub break_even_gross_spread_inr: f64,
    pub target_gross_spread_inr: f64,
    pub tds_1_pct_inr: f64,
    pub meets_target: bool,
}

pub fn wei_to_eth(wei: u128) -> f64 {
    (wei as f64) / 1e18_f64
}

pub fn evaluate_inr_profitability(
    loan_amount_wei: u128,
    final_amount_wei: u128,
    flash_loan_fee_bps: u128,
    dex_fees_included_in_quote: bool,
    dex_fee_bps: u128,
    gas_cost_wei: u128,
    eth_inr_rate: f64,
    min_net_profit_inr: f64,
) -> InrTaxEvaluation {
    evaluate_inr_profitability_for_asset(
        loan_amount_wei,
        final_amount_wei,
        18,
        eth_inr_rate,
        flash_loan_fee_bps,
        dex_fees_included_in_quote,
        dex_fee_bps,
        gas_cost_wei,
        eth_inr_rate,
        min_net_profit_inr,
    )
}

pub fn evaluate_inr_profitability_for_asset(
    loan_amount_units: u128,
    final_amount_units: u128,
    loan_decimals: u8,
    loan_asset_inr_rate: f64,
    flash_loan_fee_bps: u128,
    dex_fees_included_in_quote: bool,
    dex_fee_bps: u128,
    gas_cost_wei: u128,
    eth_inr_rate: f64,
    min_net_profit_inr: f64,
) -> InrTaxEvaluation {
    let scale = 10_f64.powi(loan_decimals as i32);
    let acquisition_cost_inr = (loan_amount_units as f64 / scale) * loan_asset_inr_rate;
    let output_value_inr = (final_amount_units as f64 / scale) * loan_asset_inr_rate;

    // When getAmountsOut is used, DEX swap fees are already deducted from output_value_inr.
    // We still record dex_fees_inr for break-even / target spread visibility.
    let dex_fees_inr = if dex_fees_included_in_quote {
        0.0
    } else {
        acquisition_cost_inr * (dex_fee_bps as f64 / 10_000.0)
    };

    let flash_loan_fee_inr =
        acquisition_cost_inr * (flash_loan_fee_bps as f64 / 10_000.0);
    let gas_cost_inr = wei_to_eth(gas_cost_wei) * eth_inr_rate;

    let gross_gain_inr = output_value_inr - acquisition_cost_inr;
    let tax_liability_inr = EFFECTIVE_TAX_RATE * gross_gain_inr.max(0.0);

    let true_net_profit_inr =
        gross_gain_inr - tax_liability_inr - gas_cost_inr - dex_fees_inr - flash_loan_fee_inr;

    let break_even_gross_spread_inr =
        dex_fees_inr + flash_loan_fee_inr + (gas_cost_inr / POST_TAX_RETENTION);
    let target_gross_spread_inr = dex_fees_inr
        + flash_loan_fee_inr
        + ((gas_cost_inr + min_net_profit_inr) / POST_TAX_RETENTION);

    let tds_1_pct_inr = TDS_RATE * output_value_inr.max(0.0);
    let meets_target = true_net_profit_inr >= min_net_profit_inr && gross_gain_inr > 0.0;

    InrTaxEvaluation {
        acquisition_cost_inr,
        output_value_inr,
        gross_gain_inr,
        tax_liability_inr,
        gas_cost_inr,
        dex_fees_inr,
        flash_loan_fee_inr,
        true_net_profit_inr,
        break_even_gross_spread_inr,
        target_gross_spread_inr,
        tds_1_pct_inr,
        meets_target,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_break_even_and_target_inr_85_zero_fee_balancer() {
        // 1 ETH = INR 300,000. Loan = 1 ETH. Gas = INR 5.00. Balancer fee = 0 bps.
        // Target gross spread = 0 + 0 + (5 + 85) / 0.688 = 130.81395 INR
        let eth_inr = 300_000.0;
        let loan_wei: u128 = 1_000_000_000_000_000_000;
        // 5 INR in wei = (5 / 300000) * 1e18
        let gas_wei: u128 = 16_666_666_666_667;

        // Case 1: Gross gain = INR 120 (< target 130.81) -> rejected
        // 120 INR in wei = 0.0004 ETH = 400_000_000_000_000 wei
        let below_target = evaluate_inr_profitability(
            loan_wei,
            loan_wei + 400_000_000_000_000,
            0,
            true,
            60,
            gas_wei,
            eth_inr,
            PHASE_1_MIN_NET_PROFIT_INR,
        );
        assert!(!below_target.meets_target);
        assert!(below_target.true_net_profit_inr < 85.0);

        // Case 2: Gross gain = INR 150 (> target 130.81) -> tax = 46.80, net ~ 98.20 >= 85 -> approved
        // 150 INR in wei = 0.0005 ETH = 500_000_000_000_000 wei
        let above_target = evaluate_inr_profitability(
            loan_wei,
            loan_wei + 500_000_000_000_000,
            0,
            true,
            60,
            gas_wei,
            eth_inr,
            PHASE_1_MIN_NET_PROFIT_INR,
        );
        assert!(above_target.meets_target);
        assert!((above_target.tax_liability_inr - 46.80).abs() < 0.05);
        assert!(above_target.true_net_profit_inr >= 85.0);
    }

    #[test]
    fn test_break_even_formula_accuracy() {
        let eval = evaluate_inr_profitability(
            1_000_000_000_000_000_000,
            1_000_000_000_000_000_000,
            0,
            true,
            60,
            16_666_666_666_667, // ~5 INR gas
            300_000.0,
            85.0,
        );
        // break_even = gas / 0.688 ~= 7.267 INR
        assert!((eval.break_even_gross_spread_inr - (eval.gas_cost_inr / 0.688)).abs() < 1e-6);
        assert!(
            (eval.target_gross_spread_inr - ((eval.gas_cost_inr + 85.0) / 0.688)).abs() < 1e-6
        );
    }
}
