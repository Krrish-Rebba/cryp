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

/// Reconstructs the pre-flash-fee swap output (`assetReceived`) from Solidity's
/// `ArbitrageExecuted` event (`netProfit = assetReceived - amount - feePaid`).
pub fn reconstruct_pre_fee_output_wei(
    loan_amount_wei: u128,
    post_fee_net_profit_wei: u128,
    flash_fee_paid_wei: u128,
) -> u128 {
    loan_amount_wei
        .saturating_add(flash_fee_paid_wei)
        .saturating_add(post_fee_net_profit_wei)
}

/// Canonical INR profitability and VDA tax evaluation using an exact `flash_loan_fee_wei`.
///
/// Accounting definitions:
/// - `gross_gain_inr`: pre-tax, pre-gas, pre-flash-fee gain (`output_value_inr - acquisition_cost_inr`).
/// - `tax_liability_inr`: `0.312 * max(gross_gain_inr, 0)` (statutory assumption; non-deductible costs).
/// - `true_net_profit_inr`: `gross_gain_inr - tax_liability_inr - gas_cost_inr - dex_fees_inr - flash_loan_fee_inr`.
pub fn evaluate_inr_profitability_exact_fee_wei(
    loan_amount_wei: u128,
    final_amount_wei: u128,
    flash_loan_fee_wei: u128,
    dex_fees_included_in_quote: bool,
    dex_fee_bps: u128,
    gas_cost_wei: u128,
    eth_inr_rate: f64,
    min_net_profit_inr: f64,
) -> InrTaxEvaluation {
    if !eth_inr_rate.is_finite() || eth_inr_rate <= 0.0 {
        return InrTaxEvaluation {
            acquisition_cost_inr: 0.0,
            output_value_inr: 0.0,
            gross_gain_inr: 0.0,
            tax_liability_inr: 0.0,
            gas_cost_inr: 0.0,
            dex_fees_inr: 0.0,
            flash_loan_fee_inr: 0.0,
            true_net_profit_inr: 0.0,
            break_even_gross_spread_inr: 0.0,
            target_gross_spread_inr: 0.0,
            tds_1_pct_inr: 0.0,
            meets_target: false,
        };
    }

    let acquisition_cost_inr = wei_to_eth(loan_amount_wei) * eth_inr_rate;
    let output_value_inr = wei_to_eth(final_amount_wei) * eth_inr_rate;

    // When getAmountsOut is used, DEX swap fees are already deducted from output_value_inr.
    // We still record dex_fees_inr for break-even / target spread visibility.
    let dex_fees_inr = if dex_fees_included_in_quote {
        0.0
    } else {
        acquisition_cost_inr * (dex_fee_bps as f64 / 10_000.0)
    };

    let flash_loan_fee_inr = wei_to_eth(flash_loan_fee_wei) * eth_inr_rate;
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
    let flash_loan_fee_wei = (loan_amount_wei.saturating_mul(flash_loan_fee_bps)) / 10_000;
    evaluate_inr_profitability_exact_fee_wei(
        loan_amount_wei,
        final_amount_wei,
        flash_loan_fee_wei,
        dex_fees_included_in_quote,
        dex_fee_bps,
        gas_cost_wei,
        eth_inr_rate,
        min_net_profit_inr,
    )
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

    #[test]
    fn test_accounting_invariants_single_fee_count_and_executor_replay_parity() {
        // 10 ETH loan, 5 bps flash fee (0.005 ETH), 0.02 ETH gross swap output surplus (pre-fee)
        let loan_wei: u128 = 10_000_000_000_000_000_000;
        let flash_fee_bps: u128 = 5;
        let expected_fee_wei: u128 = 5_000_000_000_000_000; // 0.005 ETH
        let pre_fee_final_wei: u128 = loan_wei + 20_000_000_000_000_000; // +0.02 ETH pre-fee
        let gas_wei: u128 = 100_000_000_000_000; // 0.0001 ETH
        let eth_inr = 200_000.0;

        // 1. Simulator path (bps)
        let sim_eval = evaluate_inr_profitability(
            loan_wei,
            pre_fee_final_wei,
            flash_fee_bps,
            true,
            0,
            gas_wei,
            eth_inr,
            1.0,
        );

        // 2. Solidity ArbitrageExecuted emits post-fee netProfit = assetReceived - loan - feePaid
        let solidity_net_profit_wei = pre_fee_final_wei - loan_wei - expected_fee_wei;
        let exec_pre_fee_wei =
            reconstruct_pre_fee_output_wei(loan_wei, solidity_net_profit_wei, expected_fee_wei);
        assert_eq!(exec_pre_fee_wei, pre_fee_final_wei);
        let exec_eval = evaluate_inr_profitability_exact_fee_wei(
            loan_wei,
            exec_pre_fee_wei,
            expected_fee_wei,
            true,
            0,
            gas_wei,
            eth_inr,
            1.0,
        );

        // 3. Replay path (exact fee wei)
        let replay_eval = evaluate_inr_profitability_exact_fee_wei(
            loan_wei,
            pre_fee_final_wei,
            expected_fee_wei,
            true,
            0,
            gas_wei,
            eth_inr,
            1.0,
        );

        assert_eq!(sim_eval, exec_eval);
        assert_eq!(exec_eval, replay_eval);

        // Fee counted exactly once: 0.005 ETH * 200,000 = 1,000 INR
        assert!((sim_eval.flash_loan_fee_inr - 1_000.0).abs() < 1e-9);
        // Gross = 0.02 ETH * 200,000 = 4,000 INR; Tax = 0.312 * 4,000 = 1,248 INR
        assert!((sim_eval.gross_gain_inr - 4_000.0).abs() < 1e-9);
        assert!((sim_eval.tax_liability_inr - 1_248.0).abs() < 1e-9);
        // Net = 4000 - 1248 - 20 (gas) - 1000 (flash fee) = 1732 INR
        assert!((sim_eval.true_net_profit_inr - 1_732.0).abs() < 1e-9);
    }

    #[test]
    fn test_accounting_edge_cases_rounding_and_tax_separation() {
        // Negative gross gain -> tax_liability_inr MUST be 0.0 (never negative tax credit)
        let loss_eval = evaluate_inr_profitability_exact_fee_wei(
            1_000_000_000_000_000_000,
            999_000_000_000_000_000,
            0,
            true,
            0,
            10_000_000_000_000,
            150_000.0,
            1.0,
        );
        assert!(loss_eval.gross_gain_inr < 0.0);
        assert_eq!(loss_eval.tax_liability_inr, 0.0);
        assert!(!loss_eval.meets_target);
        assert!(loss_eval.true_net_profit_inr < loss_eval.gross_gain_inr);

        // Zero / non-finite ETH/INR rate -> safe fail-closed zero evaluation
        let bad_rate = evaluate_inr_profitability_exact_fee_wei(
            1_000_000,
            2_000_000,
            0,
            true,
            0,
            100,
            f64::NAN,
            1.0,
        );
        assert!(!bad_rate.meets_target);
        assert_eq!(bad_rate.true_net_profit_inr, 0.0);
        assert_eq!(bad_rate.tax_liability_inr, 0.0);

        // Fractional wei & small sub-paise rounding: tax + net + costs == gross_gain_inr
        let tiny = evaluate_inr_profitability_exact_fee_wei(
            5_000_000_000_000_000,
            5_000_139_735_509_579,
            123_456_789,
            false,
            30,
            1_750_000_000_000,
            127_252.12,
            1.0,
        );
        let lhs = tiny.true_net_profit_inr
            + tiny.tax_liability_inr
            + tiny.gas_cost_inr
            + tiny.dex_fees_inr
            + tiny.flash_loan_fee_inr;
        assert!((lhs - tiny.gross_gain_inr).abs() < 1e-12);
    }
}
