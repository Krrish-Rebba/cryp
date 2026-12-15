use crate::tax::TDS_ANNUAL_THRESHOLD_INR;
use crate::types::SimulatedTrade;
use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection};
use std::fs::OpenOptions;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct LedgerSummary {
    pub cumulative_true_net_profit_inr: f64,
    pub cumulative_tax_reserve_inr: f64,
    pub cumulative_turnover_inr: f64,
    pub daily_reverts: u32,
}

pub struct VirtualLedger {
    conn: Connection,
    csv_path: String,
}

impl VirtualLedger {
    pub fn new(db_path: &str, csv_path: &str) -> Result<Self> {
        let conn = Connection::open(db_path)?;

        // Migrate legacy vda_trades schema if it lacks the `symbol` column
        let has_legacy_table: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='vda_trades'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;

        if has_legacy_table {
            let mut stmt = conn.prepare("PRAGMA table_info(vda_trades)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !cols.iter().any(|c| c == "symbol") {
                conn.execute("DROP TABLE vda_trades", [])?;
            }
        }

        conn.execute(
            "CREATE TABLE IF NOT EXISTS vda_trades (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_utc TEXT NOT NULL,
                tx_hash TEXT NOT NULL,
                block_number INTEGER NOT NULL,
                symbol TEXT NOT NULL,
                direction TEXT NOT NULL,
                loan_amount_wei TEXT NOT NULL,
                final_amount_wei TEXT NOT NULL,
                gross_gain_inr REAL NOT NULL,
                tax_liability_inr REAL NOT NULL,
                gas_cost_inr REAL NOT NULL,
                flash_loan_fee_inr REAL NOT NULL,
                true_net_profit_inr REAL NOT NULL,
                tds_1_pct_inr REAL NOT NULL,
                is_paper INTEGER NOT NULL
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS ledger_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                cumulative_true_net_profit_inr REAL NOT NULL DEFAULT 0.0,
                cumulative_tax_reserve_inr REAL NOT NULL DEFAULT 0.0,
                cumulative_turnover_inr REAL NOT NULL DEFAULT 0.0,
                last_revert_date TEXT NOT NULL DEFAULT '',
                daily_reverts INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )?;

        conn.execute(
            "INSERT OR IGNORE INTO ledger_state (id) VALUES (1)",
            [],
        )?;

        if !Path::new(csv_path).exists() {
            let mut wtr = csv::Writer::from_path(csv_path)?;
            wtr.write_record([
                "timestamp_utc",
                "tx_hash",
                "block_number",
                "symbol",
                "direction",
                "loan_amount_wei",
                "final_amount_wei",
                "gross_gain_inr",
                "tax_liability_inr",
                "gas_cost_inr",
                "flash_loan_fee_inr",
                "true_net_profit_inr",
                "tds_1_pct_inr",
                "is_paper",
            ])?;
            wtr.flush()?;
        }

        Ok(Self {
            conn,
            csv_path: csv_path.to_string(),
        })
    }

    pub fn summary(&self) -> Result<LedgerSummary> {
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let (net, tax, turnover, last_date, reverts): (f64, f64, f64, String, u32) = self
            .conn
            .query_row(
                "SELECT cumulative_true_net_profit_inr, cumulative_tax_reserve_inr, cumulative_turnover_inr, last_revert_date, daily_reverts FROM ledger_state WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;

        let daily_reverts = if last_date == today { reverts } else { 0 };
        Ok(LedgerSummary {
            cumulative_true_net_profit_inr: net,
            cumulative_tax_reserve_inr: tax,
            cumulative_turnover_inr: turnover,
            daily_reverts,
        })
    }

    pub fn record_revert(&self) -> Result<u32> {
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let current = self.summary()?.daily_reverts + 1;
        self.conn.execute(
            "UPDATE ledger_state SET last_revert_date = ?1, daily_reverts = ?2 WHERE id = 1",
            params![today, current],
        )?;
        Ok(current)
    }

    pub fn record_trade(
        &self,
        tx_hash: &str,
        block_number: u64,
        trade: &SimulatedTrade,
        eth_inr_rate: f64,
        is_paper: bool,
    ) -> Result<LedgerSummary> {
        let ts = Utc::now().to_rfc3339();
        let turnover_inr =
            (trade.signal.expected_final_wei as f64 / 1e18_f64) * eth_inr_rate;

        self.conn.execute(
            "INSERT INTO vda_trades (
                timestamp_utc, tx_hash, block_number, symbol, direction,
                loan_amount_wei, final_amount_wei, gross_gain_inr, tax_liability_inr,
                gas_cost_inr, flash_loan_fee_inr, true_net_profit_inr, tds_1_pct_inr, is_paper
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                ts,
                tx_hash,
                block_number as i64,
                trade.signal.pair.symbol,
                trade.signal.direction_label,
                trade.signal.candidate_loan_wei.to_string(),
                trade.signal.expected_final_wei.to_string(),
                trade.gross_gain_inr,
                trade.tax_liability_inr,
                trade.gas_cost_inr,
                trade.flash_loan_fee_inr,
                trade.true_net_profit_inr,
                trade.tds_1_pct_inr,
                if is_paper { 1 } else { 0 },
            ],
        )?;

        self.conn.execute(
            "UPDATE ledger_state
             SET cumulative_true_net_profit_inr = cumulative_true_net_profit_inr + ?1,
                 cumulative_tax_reserve_inr = cumulative_tax_reserve_inr + ?2,
                 cumulative_turnover_inr = cumulative_turnover_inr + ?3
             WHERE id = 1",
            params![
                trade.true_net_profit_inr,
                trade.tax_liability_inr,
                turnover_inr
            ],
        )?;

        let file = OpenOptions::new().append(true).open(&self.csv_path)?;
        let mut wtr = csv::Writer::from_writer(file);
        wtr.write_record([
            ts,
            tx_hash.to_string(),
            block_number.to_string(),
            trade.signal.pair.symbol.clone(),
            trade.signal.direction_label.to_string(),
            trade.signal.candidate_loan_wei.to_string(),
            trade.signal.expected_final_wei.to_string(),
            format!("{:.2}", trade.gross_gain_inr),
            format!("{:.2}", trade.tax_liability_inr),
            format!("{:.2}", trade.gas_cost_inr),
            format!("{:.2}", trade.flash_loan_fee_inr),
            format!("{:.2}", trade.true_net_profit_inr),
            format!("{:.2}", trade.tds_1_pct_inr),
            is_paper.to_string(),
        ])?;
        wtr.flush()?;

        let summary = self.summary()?;
        if summary.cumulative_turnover_inr >= TDS_ANNUAL_THRESHOLD_INR {
            tracing::warn!(
                turnover_inr = summary.cumulative_turnover_inr,
                "Cumulative swap turnover crossed INR 50,000 1% TDS reporting threshold"
            );
        }

        Ok(summary)
    }
}
