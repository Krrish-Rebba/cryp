use crate::tax::ProfitBreakdown;
use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection};
use std::fs::OpenOptions;
use std::path::Path;

pub struct TaxLogger {
    conn: Connection,
    csv_path: String,
}

impl TaxLogger {
    pub fn new(db_path: &str, csv_path: &str) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS vda_trades (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_utc TEXT NOT NULL,
                tx_hash TEXT NOT NULL,
                block_number INTEGER NOT NULL,
                asset TEXT NOT NULL,
                target_token TEXT NOT NULL,
                loan_amount_wei TEXT NOT NULL,
                final_amount_wei TEXT NOT NULL,
                gross_gain_wei TEXT NOT NULL,
                aave_fee_wei TEXT NOT NULL,
                gas_cost_wei TEXT NOT NULL,
                india_tax_wei TEXT NOT NULL,
                tds_1_pct_wei TEXT NOT NULL,
                post_tax_net_wei TEXT NOT NULL,
                eth_inr_rate REAL NOT NULL,
                india_tax_inr REAL NOT NULL,
                post_tax_net_inr REAL NOT NULL
            )",
            [],
        )?;

        if !Path::new(csv_path).exists() {
            let mut wtr = csv::Writer::from_path(csv_path)?;
            wtr.write_record([
                "timestamp_utc",
                "tx_hash",
                "block_number",
                "asset",
                "target_token",
                "loan_amount_wei",
                "final_amount_wei",
                "gross_gain_wei",
                "aave_fee_wei",
                "gas_cost_wei",
                "india_tax_wei",
                "tds_1_pct_wei",
                "post_tax_net_wei",
                "eth_inr_rate",
                "india_tax_inr",
                "post_tax_net_inr",
            ])?;
            wtr.flush()?;
        }

        Ok(Self {
            conn,
            csv_path: csv_path.to_string(),
        })
    }

    pub fn record_trade(
        &self,
        tx_hash: &str,
        block_number: u64,
        asset: &str,
        target_token: &str,
        breakdown: &ProfitBreakdown,
        eth_inr_rate: f64,
    ) -> Result<()> {
        let ts = Utc::now().to_rfc3339();
        let wei_to_eth = |w: i128| -> f64 { (w as f64) / 1e18_f64 };
        let india_tax_inr = wei_to_eth(breakdown.india_tax as i128) * eth_inr_rate;
        let post_tax_net_inr = wei_to_eth(breakdown.post_tax_net) * eth_inr_rate;

        self.conn.execute(
            "INSERT INTO vda_trades (
                timestamp_utc, tx_hash, block_number, asset, target_token,
                loan_amount_wei, final_amount_wei, gross_gain_wei, aave_fee_wei,
                gas_cost_wei, india_tax_wei, tds_1_pct_wei, post_tax_net_wei,
                eth_inr_rate, india_tax_inr, post_tax_net_inr
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                ts,
                tx_hash,
                block_number as i64,
                asset,
                target_token,
                breakdown.loan_amount.to_string(),
                breakdown.final_amount.to_string(),
                breakdown.gross_swap_gain.to_string(),
                breakdown.aave_fee.to_string(),
                breakdown.gas_cost.to_string(),
                breakdown.india_tax.to_string(),
                breakdown.tds_1_pct.to_string(),
                breakdown.post_tax_net.to_string(),
                eth_inr_rate,
                india_tax_inr,
                post_tax_net_inr,
            ],
        )?;

        let file = OpenOptions::new().append(true).open(&self.csv_path)?;
        let mut wtr = csv::Writer::from_writer(file);
        wtr.write_record([
            ts,
            tx_hash.to_string(),
            block_number.to_string(),
            asset.to_string(),
            target_token.to_string(),
            breakdown.loan_amount.to_string(),
            breakdown.final_amount.to_string(),
            breakdown.gross_swap_gain.to_string(),
            breakdown.aave_fee.to_string(),
            breakdown.gas_cost.to_string(),
            breakdown.india_tax.to_string(),
            breakdown.tds_1_pct.to_string(),
            breakdown.post_tax_net.to_string(),
            format!("{eth_inr_rate:.2}"),
            format!("{india_tax_inr:.2}"),
            format!("{post_tax_net_inr:.2}"),
        ])?;
        wtr.flush()?;

        Ok(())
    }
}
