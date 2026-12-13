/// Indian VDA Tax & Arbitrage Profitability Calculator
///
/// Implements the rules documented in `m.pdf` (Income-tax Act, 2025):
/// - 30% flat tax + 4% cess = 31.2% (3120 bps) applied to GROSS swap gain.
/// - Zero deductions allowed for gas fees, flash loan fees, or MEV bribes.
/// - 1% TDS (100 bps) tracked for Schedule VDA reporting.

pub const INDIA_TAX_BPS: u128 = 3120; // 31.20%
pub const TDS_BPS: u128 = 100;        // 1.00%
pub const BPS_DENOMINATOR: u128 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfitBreakdown {
    pub loan_amount: u128,
    pub final_amount: u128,
    pub gross_swap_gain: i128,
    pub aave_fee: u128,
    pub gas_cost: u128,
    pub pre_tax_net: i128,
    pub india_tax: u128,
    pub tds_1_pct: u128,
    pub post_tax_net: i128,
    pub is_profitable: bool,
}

pub fn evaluate_profitability(
    loan_amount: u128,
    final_amount: u128,
    aave_fee_bps: u128,
    gas_cost: u128,
    min_post_tax_profit: u128,
) -> ProfitBreakdown {
    let aave_fee = (loan_amount * aave_fee_bps) / BPS_DENOMINATOR;
    let gross_swap_gain = final_amount as i128 - loan_amount as i128;

    let (india_tax, tds_1_pct) = if gross_swap_gain > 0 {
        let g = gross_swap_gain as u128;
        (
            (g * INDIA_TAX_BPS) / BPS_DENOMINATOR,
            (g * TDS_BPS) / BPS_DENOMINATOR,
        )
    } else {
        (0, 0)
    };

    let pre_tax_net = gross_swap_gain - aave_fee as i128 - gas_cost as i128;
    let post_tax_net = pre_tax_net - india_tax as i128;
    let is_profitable = post_tax_net >= min_post_tax_profit as i128 && pre_tax_net > 0;

    ProfitBreakdown {
        loan_amount,
        final_amount,
        gross_swap_gain,
        aave_fee,
        gas_cost,
        pre_tax_net,
        india_tax,
        tds_1_pct,
        post_tax_net,
        is_profitable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scenario_b_small_l2_loan_profitable() {
        // Scenario B from m.pdf (scaled in cents: $1,000 = 100_000 cents)
        // Gross gain = $5.00 (500), Aave 0.05% = $0.50 (50), Gas = $0.10 (10)
        // Pre-tax net = $4.40 (440), India tax 31.2% of $5.00 = $1.56 (156)
        // Post-tax net = $2.84 (284)
        let res = evaluate_profitability(100_000, 100_500, 5, 10, 100);
        assert_eq!(res.gross_swap_gain, 500);
        assert_eq!(res.aave_fee, 50);
        assert_eq!(res.pre_tax_net, 440);
        assert_eq!(res.india_tax, 156);
        assert_eq!(res.post_tax_net, 284);
        assert!(res.is_profitable);
    }

    #[test]
    fn test_scenario_c_medium_l2_loan_profitable() {
        // Scenario C from m.pdf (scaled in cents: $50,000 = 5_000_000 cents)
        // Gross gain = $100.00 (10_000), Aave 0.05% = $25.00 (2_500), Gas = $0.10 (10)
        // Pre-tax net = $74.90 (7_490), India tax 31.2% of $100.00 = $31.20 (3_120)
        // Post-tax net = $43.70 (4_370)
        let res = evaluate_profitability(5_000_000, 5_010_000, 5, 10, 100);
        assert_eq!(res.gross_swap_gain, 10_000);
        assert_eq!(res.aave_fee, 2_500);
        assert_eq!(res.pre_tax_net, 7_490);
        assert_eq!(res.india_tax, 3_120);
        assert_eq!(res.post_tax_net, 4_370);
        assert!(res.is_profitable);
    }

    #[test]
    fn test_scenario_d_high_gas_mev_fails_post_tax() {
        // Scenario D from m.pdf (scaled in cents: $500,000 = 50_000_000 cents)
        // Gross gain = $750.00 (75_000), Aave 0.05% = $250.00 (25_000), Gas+Bribe = $430.00 (43_000)
        // Pre-tax net = $70.00 (7_000), India tax 31.2% of $750.00 = $234.00 (23_400)
        // Post-tax net = -$164.00 (-16_400) -> NOT profitable
        let res = evaluate_profitability(50_000_000, 50_075_000, 5, 43_000, 1);
        assert_eq!(res.pre_tax_net, 7_000);
        assert_eq!(res.india_tax, 23_400);
        assert_eq!(res.post_tax_net, -16_400);
        assert!(!res.is_profitable);
    }
}
