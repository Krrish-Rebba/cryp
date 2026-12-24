use crate::tax::TDS_ANNUAL_THRESHOLD_INR;
use crate::types::SimulatedTrade;
use anyhow::Result;
use chrono::{Datelike, Utc};
use rusqlite::{params, Connection};
use std::fs::OpenOptions;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct LedgerSummary {
    pub cumulative_true_net_profit_inr: f64,
    pub cumulative_tax_reserve_inr: f64,
    pub cumulative_turnover_inr: f64,
    pub fy_label: String,
    pub daily_reverts: u32,
    pub live_wins: u32,
    pub live_reverts: u32,
}

pub struct VirtualLedger {
    conn: Connection,
    csv_path: String,
}

pub fn current_indian_fy() -> String {
    let now = Utc::now();
    let y = now.year();
    let start_year = if now.month() >= 4 { y } else { y - 1 };
    let end_short = (start_year + 1) % 100;
    format!("FY{start_year}-{end_short:02}")
}

fn inr_to_paise(inr: f64) -> i64 {
    (inr * 100.0).round() as i64
}

fn paise_to_inr(paise: i64) -> f64 {
    (paise as f64) / 100.0
}

impl VirtualLedger {
    pub fn new(db_path: &str, csv_path: &str) -> Result<Self> {
        let conn = Connection::open(db_path)?;

        // Migrate legacy vda_trades / ledger_state if missing new audit columns
        let has_legacy_state: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='ledger_state'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if has_legacy_state {
            let mut stmt = conn.prepare("PRAGMA table_info(ledger_state)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !cols.iter().any(|c| c == "cumulative_true_net_profit_paise") {
                conn.execute("DROP TABLE ledger_state", [])?;
            }
        }

        let has_legacy_trades: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='vda_trades'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if has_legacy_trades {
            let mut stmt = conn.prepare("PRAGMA table_info(vda_trades)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !cols.iter().any(|c| c == "eth_inr_rate") {
                conn.execute("DROP TABLE vda_trades", [])?;
            }
        }

        conn.execute(
            "CREATE TABLE IF NOT EXISTS vda_trades (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_utc TEXT NOT NULL,
                fy_label TEXT NOT NULL,
                tx_hash TEXT NOT NULL,
                block_number INTEGER NOT NULL,
                symbol TEXT NOT NULL,
                direction TEXT NOT NULL,
                loan_amount_wei TEXT NOT NULL,
                final_amount_wei TEXT NOT NULL,
                eth_inr_rate REAL NOT NULL,
                gross_gain_paise INTEGER NOT NULL,
                tax_liability_paise INTEGER NOT NULL,
                gas_cost_paise INTEGER NOT NULL,
                l1_data_fee_paise INTEGER NOT NULL,
                flash_loan_fee_paise INTEGER NOT NULL,
                true_net_profit_paise INTEGER NOT NULL,
                tds_1_pct_paise INTEGER NOT NULL,
                is_revert INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS paper_trades (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_utc TEXT NOT NULL,
                block_number INTEGER NOT NULL,
                symbol TEXT NOT NULL,
                direction TEXT NOT NULL,
                loan_amount_wei TEXT NOT NULL,
                final_amount_wei TEXT NOT NULL,
                eth_inr_rate REAL NOT NULL,
                gross_gain_paise INTEGER NOT NULL,
                tax_liability_paise INTEGER NOT NULL,
                gas_cost_paise INTEGER NOT NULL,
                l1_data_fee_paise INTEGER NOT NULL,
                true_net_profit_paise INTEGER NOT NULL,
                expected_value_paise INTEGER NOT NULL
            )",
            [],
        )?;

        let fy = current_indian_fy();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS ledger_state (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                fy_label TEXT NOT NULL DEFAULT '',
                cumulative_true_net_profit_paise INTEGER NOT NULL DEFAULT 0,
                cumulative_tax_reserve_paise INTEGER NOT NULL DEFAULT 0,
                cumulative_turnover_paise INTEGER NOT NULL DEFAULT 0,
                last_revert_date TEXT NOT NULL DEFAULT '',
                daily_reverts INTEGER NOT NULL DEFAULT 0,
                live_wins INTEGER NOT NULL DEFAULT 0,
                live_reverts INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )?;

        conn.execute(
            "INSERT OR IGNORE INTO ledger_state (id, fy_label) VALUES (1, ?1)",
            params![fy],
        )?;

        if !Path::new(csv_path).exists() {
            let mut wtr = csv::Writer::from_path(csv_path)?;
            wtr.write_record([
                "timestamp_utc",
                "fy_label",
                "tx_hash",
                "block_number",
                "symbol",
                "direction",
                "loan_amount_wei",
                "final_amount_wei",
                "eth_inr_rate",
                "gross_gain_inr",
                "tax_liability_inr",
                "gas_cost_inr",
                "l1_data_fee_inr",
                "flash_loan_fee_inr",
                "true_net_profit_inr",
                "tds_1_pct_inr",
                "is_paper",
                "is_revert",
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
        let current_fy = current_indian_fy();
        let (fy_label, net_p, tax_p, turn_p, last_date, reverts, live_wins, live_reverts): (
            String,
            i64,
            i64,
            i64,
            String,
            u32,
            u32,
            u32,
        ) = self.conn.query_row(
            "SELECT fy_label, cumulative_true_net_profit_paise, cumulative_tax_reserve_paise, cumulative_turnover_paise, last_revert_date, daily_reverts, live_wins, live_reverts FROM ledger_state WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
        )?;

        let daily_reverts = if last_date == today { reverts } else { 0 };
        let turnover_inr = if fy_label == current_fy {
            paise_to_inr(turn_p)
        } else {
            0.0
        };
        Ok(LedgerSummary {
            cumulative_true_net_profit_inr: paise_to_inr(net_p),
            cumulative_tax_reserve_inr: paise_to_inr(tax_p),
            cumulative_turnover_inr: turnover_inr,
            fy_label: current_fy,
            daily_reverts,
            live_wins,
            live_reverts,
        })
    }

    pub fn live_fill_rate(&self, prior_win_rate: f64) -> f64 {
        let Ok(s) = self.summary() else {
            return prior_win_rate;
        };
        let total = s.live_wins + s.live_reverts;
        if total < 10 {
            prior_win_rate
        } else {
            (s.live_wins as f64) / (total as f64)
        }
    }

    pub fn record_revert_with_gas(
        &mut self,
        tx_hash: &str,
        block_number: u64,
        symbol: &str,
        direction: &str,
        eth_inr_rate: f64,
        gas_cost_inr: f64,
        l1_data_fee_inr: f64,
    ) -> Result<u32> {
        let ts = Utc::now().to_rfc3339();
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let fy = current_indian_fy();
        let current = self.summary()?.daily_reverts + 1;
        let loss_paise = inr_to_paise(gas_cost_inr);
        let l1_paise = inr_to_paise(l1_data_fee_inr);

        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO vda_trades (
                timestamp_utc, fy_label, tx_hash, block_number, symbol, direction,
                loan_amount_wei, final_amount_wei, eth_inr_rate, gross_gain_paise,
                tax_liability_paise, gas_cost_paise, l1_data_fee_paise, flash_loan_fee_paise,
                true_net_profit_paise, tds_1_pct_paise, is_revert
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '0', '0', ?7, 0, 0, ?8, ?9, 0, ?10, 0, 1)",
            params![
                ts,
                fy,
                tx_hash,
                block_number as i64,
                symbol,
                direction,
                eth_inr_rate,
                loss_paise,
                l1_paise,
                -loss_paise,
            ],
        )?;
        // VDA losses cannot be set off against tax_liability, but do reduce cumulative net profit
        tx.execute(
            "UPDATE ledger_state
             SET last_revert_date = ?1,
                 daily_reverts = ?2,
                 live_reverts = live_reverts + 1,
                 cumulative_true_net_profit_paise = cumulative_true_net_profit_paise - ?3
             WHERE id = 1",
            params![today, current, loss_paise],
        )?;
        tx.commit()?;

        Ok(current)
    }

    pub fn record_trade(
        &mut self,
        tx_hash: &str,
        block_number: u64,
        trade: &SimulatedTrade,
        eth_inr_rate: f64,
        is_paper: bool,
    ) -> Result<LedgerSummary> {
        let ts = Utc::now().to_rfc3339();
        let fy = current_indian_fy();
        let turnover_inr = (trade.signal.expected_final_wei as f64 / 1e18_f64) * eth_inr_rate;

        let gross_p = inr_to_paise(trade.gross_gain_inr);
        let tax_p = inr_to_paise(trade.tax_liability_inr);
        let gas_p = inr_to_paise(trade.gas_cost_inr);
        let l1_p = inr_to_paise(trade.l1_data_fee_inr);
        let flash_p = inr_to_paise(trade.flash_loan_fee_inr);
        let net_p = inr_to_paise(trade.true_net_profit_inr);
        let ev_p = inr_to_paise(trade.expected_value_inr);
        let tds_p = inr_to_paise(trade.tds_1_pct_inr);
        let turn_p = inr_to_paise(turnover_inr);

        let tx = self.conn.transaction()?;
        if is_paper {
            // Keep paper trades strictly isolated from live VDA tax totals
            tx.execute(
                "INSERT INTO paper_trades (
                    timestamp_utc, block_number, symbol, direction,
                    loan_amount_wei, final_amount_wei, eth_inr_rate, gross_gain_paise,
                    tax_liability_paise, gas_cost_paise, l1_data_fee_paise,
                    true_net_profit_paise, expected_value_paise
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    ts,
                    block_number as i64,
                    trade.signal.pair.symbol,
                    trade.signal.direction_label,
                    trade.signal.candidate_loan_wei.to_string(),
                    trade.signal.expected_final_wei.to_string(),
                    eth_inr_rate,
                    gross_p,
                    tax_p,
                    gas_p,
                    l1_p,
                    net_p,
                    ev_p,
                ],
            )?;
        } else {
            tx.execute(
                "INSERT INTO vda_trades (
                    timestamp_utc, fy_label, tx_hash, block_number, symbol, direction,
                    loan_amount_wei, final_amount_wei, eth_inr_rate, gross_gain_paise,
                    tax_liability_paise, gas_cost_paise, l1_data_fee_paise, flash_loan_fee_paise,
                    true_net_profit_paise, tds_1_pct_paise, is_revert
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 0)",
                params![
                    ts,
                    fy,
                    tx_hash,
                    block_number as i64,
                    trade.signal.pair.symbol,
                    trade.signal.direction_label,
                    trade.signal.candidate_loan_wei.to_string(),
                    trade.signal.expected_final_wei.to_string(),
                    eth_inr_rate,
                    gross_p,
                    tax_p,
                    gas_p,
                    l1_p,
                    flash_p,
                    net_p,
                    tds_p,
                ],
            )?;

            tx.execute(
                "UPDATE ledger_state
                 SET cumulative_true_net_profit_paise = cumulative_true_net_profit_paise + ?1,
                     cumulative_tax_reserve_paise = cumulative_tax_reserve_paise + ?2,
                     cumulative_turnover_paise = CASE WHEN fy_label = ?3 THEN cumulative_turnover_paise + ?4 ELSE ?4 END,
                     fy_label = ?3,
                     live_wins = live_wins + 1
                 WHERE id = 1",
                params![net_p, tax_p, fy, turn_p],
            )?;
        }
        tx.commit()?;

        let file = OpenOptions::new().append(true).open(&self.csv_path)?;
        let mut wtr = csv::Writer::from_writer(file);
        wtr.write_record([
            ts,
            fy,
            tx_hash.to_string(),
            block_number.to_string(),
            trade.signal.pair.symbol.clone(),
            trade.signal.direction_label.to_string(),
            trade.signal.candidate_loan_wei.to_string(),
            trade.signal.expected_final_wei.to_string(),
            format!("{eth_inr_rate:.2}"),
            format!("{:.2}", trade.gross_gain_inr),
            format!("{:.2}", trade.tax_liability_inr),
            format!("{:.2}", trade.gas_cost_inr),
            format!("{:.2}", trade.l1_data_fee_inr),
            format!("{:.2}", trade.flash_loan_fee_inr),
            format!("{:.2}", trade.true_net_profit_inr),
            format!("{:.2}", trade.tds_1_pct_inr),
            is_paper.to_string(),
            "false".to_string(),
        ])?;
        wtr.flush()?;

        let summary = self.summary()?;
        if !is_paper && summary.cumulative_turnover_inr >= TDS_ANNUAL_THRESHOLD_INR {
            tracing::warn!(
                fy = %summary.fy_label,
                turnover_inr = summary.cumulative_turnover_inr,
                "FY cumulative live swap turnover crossed INR 50,000 1% TDS reporting threshold"
            );
        }

        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ArbitrageSignal, DexKind, SwapLegSpec, WatchedPair};
    use alloy::primitives::{Address, U256};

    fn dummy_trade(net_inr: f64, tax_inr: f64) -> SimulatedTrade {
        let leg = SwapLegSpec {
            kind: DexKind::UniswapV3,
            router: Address::ZERO,
            factory: Address::ZERO,
            fee_or_tick_spacing: 500,
            stable: false,
        };
        SimulatedTrade {
            signal: ArbitrageSignal {
                block_number: 100,
                pair: WatchedPair {
                    symbol: "WETH/USDC".into(),
                    base_token: Address::ZERO,
                    quote_token: Address::ZERO,
                    router_a: Address::ZERO,
                    router_b: Address::ZERO,
                },
                leg1: leg,
                leg2: leg,
                direction_label: "V3->AeroCL",
                candidate_loan_wei: 100_000_000_000_000_000,
                expected_final_wei: 100_100_000_000_000_000,
                detected_at: std::time::Instant::now(),
                ws_rx_to_consume_us: Some(0),
                consume_to_scan_start_us: 0,
                rpc_quote_us: 0,
                rate_limit_sleep_us: 0,
                route_compute_us: 0,
                prefilter_us: 0,
                ingest_to_candidate_us: Some(0),
                is_recovery: false,
            },
            estimated_gas_units: 350_000,
            gas_price_wei: 10_000_000,
            priority_fee_wei: 1_000_000,
            l1_data_fee_wei: 100_000_000_000,
            min_onchain_profit_wei: U256::ZERO,
            eth_inr_rate: 300_000.0,
            gross_gain_inr: net_inr + tax_inr + 0.5,
            tax_liability_inr: tax_inr,
            gas_cost_inr: 0.5,
            l1_data_fee_inr: 0.03,
            dex_fees_inr: 0.0,
            flash_loan_fee_inr: 0.0,
            true_net_profit_inr: net_inr,
            expected_value_inr: net_inr * 0.7,
            tds_1_pct_inr: 300.0,
        }
    }

    #[test]
    fn test_paper_trades_isolated_and_reverts_record_gas_loss() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_ledger_test.db");
        let csv = dir.join("cryp_qa_ledger_test.csv");
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&csv);

        let mut ledger = VirtualLedger::new(db.to_str().unwrap(), csv.to_str().unwrap()).unwrap();
        let trade = dummy_trade(10.0, 4.5);

        // Paper trade must NOT increment live tax totals
        let s1 = ledger
            .record_trade("SHADOW_1", 100, &trade, 300_000.0, true)
            .unwrap();
        assert_eq!(s1.cumulative_true_net_profit_inr, 0.0);
        assert_eq!(s1.cumulative_tax_reserve_inr, 0.0);

        // Live trade increments live totals
        let s2 = ledger
            .record_trade("0xabc", 101, &trade, 300_000.0, false)
            .unwrap();
        assert!((s2.cumulative_true_net_profit_inr - 10.0).abs() < 1e-6);
        assert!((s2.cumulative_tax_reserve_inr - 4.5).abs() < 1e-6);

        // Revert records gas loss without reducing tax reserve
        let rev = ledger
            .record_revert_with_gas("0xdef", 102, "WETH/USDC", "V3->AeroCL", 300_000.0, 1.5, 0.1)
            .unwrap();
        assert_eq!(rev, 1);
        let s3 = ledger.summary().unwrap();
        assert!((s3.cumulative_true_net_profit_inr - 8.5).abs() < 1e-6);
        assert!((s3.cumulative_tax_reserve_inr - 4.5).abs() < 1e-6);

        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&csv);
    }

    #[test]
    fn test_durable_recovery_ledger_dedup_and_restart_persistence() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_durable_recovery_test.db");
        let _ = std::fs::remove_file(&db);

        {
            let ledger = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            // Duplicate enqueues and drops for same block must NOT inflate unique totals,
            // while transition/event counters record every event.
            ledger.mark_enqueued(100).unwrap();
            ledger.mark_enqueued(100).unwrap();
            ledger.mark_dropped(101).unwrap();
            ledger.mark_dropped(101).unwrap();
            ledger.mark_attempted(102).unwrap();
            ledger.mark_failed(102).unwrap();
            ledger.mark_gap_unrecovered(103).unwrap();

            // Block 101 later recovers -> recovered=1, permanently_unrecovered cleared for 101
            ledger.mark_recovered(101).unwrap();

            let s = ledger.summary().unwrap();
            assert_eq!(s.observed_blocks, 4);
            assert_eq!(s.discovered, 4);
            assert_eq!(s.enqueued, 1);
            assert_eq!(s.enqueue_events, 2);
            assert_eq!(s.dropped, 1);
            assert_eq!(s.drop_events, 2);
            assert_eq!(s.attempted, 2); // 101 (recovered) + 102 (failed)
            assert_eq!(s.recovered, 1);
            assert_eq!(s.recovery_events, 1);
            assert_eq!(s.failed, 1);
            assert_eq!(s.failure_events, 1);
            assert_eq!(s.permanently_unrecovered, 2); // 102 (failed) + 103 (gap unrecovered)
        }

        // Reopen from disk (simulating process restart) -> totals survive and reconcile
        {
            let ledger2 = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let s2 = ledger2.summary().unwrap();
            assert_eq!(s2.observed_blocks, 4);
            assert_eq!(s2.discovered, 4);
            assert_eq!(s2.recovered, 1);
            assert_eq!(s2.enqueue_events, 2);
            assert_eq!(s2.drop_events, 2);
            assert_eq!(s2.permanently_unrecovered, 2);

            // Exact-scanning 102 clears failed/permanently_unrecovered for 102
            ledger2.mark_exact_scanned(102).unwrap();
            let s3 = ledger2.summary().unwrap();
            assert_eq!(s3.permanently_unrecovered, 1); // only 103 remains
            assert_eq!(s3.realtime_scanned_blocks, 1);
            assert_eq!(s3.exact_scan_events, 1);
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_durable_recovery_ledger_realtime_only_and_write_errors() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_durable_rt_err_test.db");
        let _ = std::fs::remove_file(&db);

        let ledger = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
        // Realtime-only block (never entered recovery) must be recorded
        ledger.mark_exact_scanned(500).unwrap();
        ledger.mark_exact_scanned(500).unwrap();
        let s = ledger.summary().unwrap();
        assert_eq!(s.observed_blocks, 1);
        assert_eq!(s.realtime_scanned_blocks, 1);
        assert_eq!(s.discovered, 0);
        assert_eq!(s.exact_scan_events, 2);

        // Enforce read-only mode to verify SQLite write failures surface as Err(...)
        ledger
            .conn
            .execute_batch("PRAGMA query_only = ON;")
            .unwrap();
        let err = ledger.mark_exact_scanned(501);
        assert!(
            err.is_err(),
            "SQLite write error must be surfaced, not swallowed"
        );

        drop(ledger);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_durable_recovery_legacy_schema_migration_and_idempotency() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_durable_migration_test.db");
        let _ = std::fs::remove_file(&db);

        // Create legacy Phase 0.6.10 9-column recovery_blocks table and insert a row
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "CREATE TABLE recovery_blocks (
                    block_number INTEGER PRIMARY KEY,
                    discovered INTEGER NOT NULL DEFAULT 0,
                    enqueued INTEGER NOT NULL DEFAULT 0,
                    dropped INTEGER NOT NULL DEFAULT 0,
                    attempted INTEGER NOT NULL DEFAULT 0,
                    recovered INTEGER NOT NULL DEFAULT 0,
                    failed INTEGER NOT NULL DEFAULT 0,
                    permanently_unrecovered INTEGER NOT NULL DEFAULT 0,
                    updated_at_utc TEXT NOT NULL
                )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO recovery_blocks (block_number, discovered, enqueued, permanently_unrecovered, updated_at_utc)
                 VALUES (777, 1, 1, 1, '2026-12-21T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        // Open twice -> migration must preserve legacy row and be idempotent
        {
            let ledger1 = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let s1 = ledger1.summary().unwrap();
            assert_eq!(s1.observed_blocks, 1);
            assert_eq!(s1.discovered, 1);
            assert_eq!(s1.permanently_unrecovered, 1);
        }
        {
            let ledger2 = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let s2 = ledger2.summary().unwrap();
            assert_eq!(s2.observed_blocks, 1);
            assert_eq!(s2.permanently_unrecovered, 1);
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_durable_recovery_interrupted_shutdown_classification() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_durable_session_test.db");
        let _ = std::fs::remove_file(&db);

        // Session 1 starts and simulates crash (no finish_session_clean)
        {
            let l1 = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let s1 = l1.start_session("commit_a").unwrap();
            assert_eq!(s1.prior_unclean_sessions, 0);
        }

        // Session 2 starts -> must classify Session 1 as UNCLEAN_INTERRUPTED
        {
            let l2 = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let s2 = l2.start_session("commit_b").unwrap();
            assert_eq!(s2.prior_unclean_sessions, 1);
            assert_eq!(l2.unclean_session_count().unwrap(), 1);
            l2.finish_session_clean(s2.session_id).unwrap();
        }

        // Session 3 starts -> prior_unclean_sessions is 0 since Session 2 shut down cleanly
        {
            let l3 = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let s3 = l3.start_session("commit_c").unwrap();
            assert_eq!(s3.prior_unclean_sessions, 0);
            assert_eq!(l3.unclean_session_count().unwrap(), 1); // historical Session 1 remains recorded
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_durable_recovery_idempotent_events_and_reconciliation() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_durable_events_test.db");
        let _ = std::fs::remove_file(&db);

        {
            let ledger = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let sess = ledger.start_session("commit_x").unwrap();
            let k1 = canonical_event_key(8453, 100, "EXACT_SCANNED", "realtime_scan");

            // Duplicate event_key within same chain+session must apply only once
            let first = ledger
                .record_idempotent_transition_for_chain(
                    8453,
                    sess.session_id,
                    &k1,
                    100,
                    "EXACT_SCANNED",
                )
                .unwrap();
            let second = ledger
                .record_idempotent_transition_for_chain(
                    8453,
                    sess.session_id,
                    &k1,
                    100,
                    "EXACT_SCANNED",
                )
                .unwrap();
            assert!(first);
            assert!(!second);

            // Different chain or different context does not collide and is isolated in recovery_blocks
            let k_arb = canonical_event_key(42161, 100, "EXACT_SCANNED", "realtime_scan");
            assert!(ledger
                .record_idempotent_transition_for_chain(
                    42161,
                    sess.session_id,
                    &k_arb,
                    100,
                    "EXACT_SCANNED"
                )
                .unwrap());

            // Chain-state isolation: block 100 on 8453 vs 42161 have independent recovery_blocks rows & summaries
            let s_base = ledger.summary_for_chain(8453).unwrap();
            let s_arb = ledger.summary_for_chain(42161).unwrap();
            assert_eq!(s_base.observed_blocks, 1);
            assert_eq!(s_arb.observed_blocks, 1);
            assert_eq!(ledger.summary().unwrap().observed_blocks, 2);

            // Unsupported transition MUST return Err and MUST NOT insert an event row
            let bad_tr = ledger.record_idempotent_transition_for_chain(
                8453,
                sess.session_id,
                "bad_key",
                101,
                "NO_SUCH_TRANSITION",
            );
            assert!(bad_tr.is_err());
            assert_eq!(ledger.event_count().unwrap(), 2);

            // Reconciliation matches when session durable unique counts match in-memory counts (chain-filtered!)
            let ok_rec = ledger
                .reconcile_in_memory(8453, sess.session_id, Some(1), Some(0), Some(0), Some(0))
                .unwrap();
            assert!(ok_rec.in_sync);
            assert!(ok_rec.discrepancies.is_empty());

            // Reconciliation detects BOTH directions: durable < in_memory AND durable > in_memory
            let dir_both = ledger
                .reconcile_in_memory(8453, sess.session_id, Some(5), Some(2), Some(0), Some(0))
                .unwrap();
            assert!(!dir_both.in_sync);
            assert_eq!(dir_both.discrepancies.len(), 2);

            // Add an extra enqueued block on 8453 so durable > in_memory (1 > 0) is also detected
            let k_enq = canonical_event_key(8453, 102, "ENQUEUED", "backlog_enqueue");
            ledger
                .record_idempotent_transition_for_chain(
                    8453,
                    sess.session_id,
                    &k_enq,
                    102,
                    "ENQUEUED",
                )
                .unwrap();
            let dir_gt = ledger
                .reconcile_in_memory(8453, sess.session_id, Some(1), Some(0), Some(0), Some(0))
                .unwrap();
            assert!(!dir_gt.in_sync);
            assert!(dir_gt.discrepancies[0].contains("> in_memory"));

            // Unavailable in-memory counter (None) must be flagged, not treated as 0
            let unavail = ledger
                .reconcile_in_memory(8453, sess.session_id, None, Some(1), Some(0), Some(0))
                .unwrap();
            assert!(!unavail.in_sync);
            assert!(unavail.discrepancies[0].contains("unavailable"));

            // Chain 42161 summary & reconciliation remain unaffected by 8453's block 102
            let arb_rec = ledger
                .reconcile_in_memory(42161, sess.session_id, Some(1), Some(0), Some(0), Some(0))
                .unwrap();
            assert!(arb_rec.in_sync);

            ledger.finish_session_clean(sess.session_id).unwrap();
        }

        // Restart: duplicate key in new session is isolated by session_id, while same session key stays deduped
        {
            let ledger2 = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
            let sess2 = ledger2.start_session("commit_y").unwrap();
            let k1 = canonical_event_key(8453, 100, "EXACT_SCANNED", "realtime_scan");
            assert!(ledger2
                .record_idempotent_transition_for_chain(
                    8453,
                    sess2.session_id,
                    &k1,
                    100,
                    "EXACT_SCANNED"
                )
                .unwrap());
            // Replaying same key in sess2 is still deduplicated
            assert!(!ledger2
                .record_idempotent_transition_for_chain(
                    8453,
                    sess2.session_id,
                    &k1,
                    100,
                    "EXACT_SCANNED"
                )
                .unwrap());
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_durable_recovery_atomic_rollback_on_state_update_failure() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_durable_rollback_test.db");
        let _ = std::fs::remove_file(&db);

        let ledger = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
        let sess = ledger.start_session("commit_rb").unwrap();

        // Inject a database-boundary failure on recovery_blocks write AFTER recovery_events insert
        ledger
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_recovery_blocks_insert
                 BEFORE INSERT ON recovery_blocks
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated recovery_blocks failure');
                 END;",
            )
            .unwrap();

        let k = canonical_event_key(8453, 999, "ENQUEUED", "backlog_enqueue");
        let res = ledger.record_idempotent_transition_for_chain(
            8453,
            sess.session_id,
            &k,
            999,
            "ENQUEUED",
        );
        assert!(
            res.is_err(),
            "Simulated recovery_blocks failure must fail the call"
        );

        // Atomicity check: recovery_events row MUST have been rolled back!
        assert_eq!(
            ledger.event_count().unwrap(),
            0,
            "Event insert must roll back on state update failure"
        );
        assert_eq!(ledger.summary().unwrap().observed_blocks, 0);

        // Drop the trigger and retry with the exact same event_key -> MUST now succeed!
        ledger
            .conn
            .execute_batch("DROP TRIGGER fail_recovery_blocks_insert;")
            .unwrap();
        let retry_ok = ledger
            .record_idempotent_transition_for_chain(8453, sess.session_id, &k, 999, "ENQUEUED")
            .unwrap();
        assert!(retry_ok, "Retry after rollback must apply cleanly");
        assert_eq!(ledger.event_count().unwrap(), 1);
        assert_eq!(ledger.summary().unwrap().enqueued, 1);

        drop(ledger);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_durable_recovery_scan_semantics_and_i64_bounds() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_durable_scan_bounds_test.db");
        let _ = std::fs::remove_file(&db);

        let ledger = DurableRecoveryLedger::new(db.to_str().unwrap()).unwrap();
        let sess = ledger.start_session("commit_scan").unwrap();

        // 1. Block 200 fails recovery, then is scanned via RECOVERY_EXACT_SCANNED:
        //    must NOT be marked realtime_scanned and must NOT clear failed state by itself.
        let k_fail = canonical_event_key(8453, 200, "FAILED", "outcome_fail");
        ledger
            .record_idempotent_transition_for_chain(8453, sess.session_id, &k_fail, 200, "FAILED")
            .unwrap();
        let k_rec_scan = canonical_event_key(8453, 200, "RECOVERY_EXACT_SCANNED", "recovery_scan");
        ledger
            .record_idempotent_transition_for_chain(
                8453,
                sess.session_id,
                &k_rec_scan,
                200,
                "RECOVERY_EXACT_SCANNED",
            )
            .unwrap();

        let s1 = ledger.summary_for_chain(8453).unwrap();
        assert_eq!(s1.realtime_scanned_blocks, 0);
        assert_eq!(s1.recovery_scanned_blocks, 1);
        assert_eq!(s1.recovery_scan_events, 1);
        assert_eq!(s1.failed, 1);
        assert_eq!(s1.permanently_unrecovered, 1);

        // 2. Block 201 fails, then is scanned via realtime EXACT_SCANNED:
        //    sets realtime_scanned = 1 and clears failed / permanently_unrecovered.
        let k_fail2 = canonical_event_key(8453, 201, "FAILED", "outcome_fail");
        ledger
            .record_idempotent_transition_for_chain(8453, sess.session_id, &k_fail2, 201, "FAILED")
            .unwrap();
        let k_rt_scan = canonical_event_key(8453, 201, "EXACT_SCANNED", "realtime_scan");
        ledger
            .record_idempotent_transition_for_chain(
                8453,
                sess.session_id,
                &k_rt_scan,
                201,
                "EXACT_SCANNED",
            )
            .unwrap();

        let s2 = ledger.summary_for_chain(8453).unwrap();
        assert_eq!(s2.realtime_scanned_blocks, 1);
        assert_eq!(s2.recovery_scanned_blocks, 1);
        assert_eq!(s2.failed, 1); // only block 200 remains failed
        assert_eq!(s2.permanently_unrecovered, 1);

        // 3. u64 > i64::MAX must be rejected cleanly before any DB write
        let too_big = (i64::MAX as u64) + 1;
        assert!(ledger
            .record_idempotent_transition_for_chain(
                too_big,
                sess.session_id,
                "k",
                1,
                "EXACT_SCANNED"
            )
            .is_err());
        assert!(ledger
            .record_idempotent_transition_for_chain(
                8453,
                sess.session_id,
                "k",
                too_big,
                "EXACT_SCANNED"
            )
            .is_err());
        assert!(ledger.mark_exact_scanned(u64::MAX).is_err());
        assert!(ledger.summary_for_chain(too_big).is_err());

        drop(ledger);
        let _ = std::fs::remove_file(&db);
    }
}

fn to_sqlite_i64(val: u64, field: &str) -> Result<i64> {
    i64::try_from(val).map_err(|_| anyhow::anyhow!("{field}={val} exceeds SQLite i64::MAX"))
}

/// Canonical deterministic event identity key scoped by chain, block, transition, and logical context.
/// Combined with `UNIQUE(chain_id, session_id, event_key)` in SQLite, this prevents collisions across
/// chains, blocks, transition types, and sessions without relying on resetting in-memory counters.
pub fn canonical_event_key(
    chain_id: u64,
    block_number: u64,
    transition: &str,
    context: &str,
) -> String {
    format!("chain:{chain_id}:blk:{block_number}:tx:{transition}:ctx:{context}")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionStartResult {
    pub session_id: i64,
    pub prior_unclean_sessions: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionUniqueSummary {
    pub exact_scanned_blocks: u64,
    pub realtime_exact_scanned_blocks: u64,
    pub recovery_exact_scanned_blocks: u64,
    pub enqueued_blocks: u64,
    pub dropped_blocks: u64,
    pub recovered_blocks: u64,
    pub failed_blocks: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DurableReconciliationReport {
    pub in_sync: bool,
    pub discrepancies: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DurableRecoverySummary {
    // Unique-block state totals (each (chain_id, block_number) contributes 0 or 1)
    pub observed_blocks: u64,
    pub realtime_scanned_blocks: u64,
    pub recovery_scanned_blocks: u64,
    pub discovered: u64,
    pub enqueued: u64,
    pub dropped: u64,
    pub attempted: u64,
    pub recovered: u64,
    pub failed: u64,
    pub permanently_unrecovered: u64,
    // Transition/event totals (incremented on every lifecycle event)
    pub enqueue_events: u64,
    pub drop_events: u64,
    pub attempt_events: u64,
    pub recovery_events: u64,
    pub failure_events: u64,
    pub exact_scan_events: u64,
    pub recovery_scan_events: u64,
}

/// Persistent SQLite all-observed-blocks lifecycle ledger tracking both unique block states
/// and lifecycle transition counts across restarts.
pub struct DurableRecoveryLedger {
    conn: Connection,
}

impl DurableRecoveryLedger {
    pub fn new(db_path: &str) -> Result<Self> {
        let conn = Connection::open(db_path)?;

        let has_blocks_table: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='recovery_blocks'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;

        if has_blocks_table {
            // First ensure intermediate columns exist on legacy single-chain table before migrating PK
            let mut existing_cols = std::collections::HashSet::new();
            {
                let mut stmt = conn.prepare("PRAGMA table_info(recovery_blocks)")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
                for c in rows {
                    existing_cols.insert(c?);
                }
            }
            let pre_migrations = [
                ("observed", "INTEGER NOT NULL DEFAULT 1"),
                ("realtime_scanned", "INTEGER NOT NULL DEFAULT 0"),
                ("recovery_scanned", "INTEGER NOT NULL DEFAULT 0"),
                ("enqueue_events", "INTEGER NOT NULL DEFAULT 0"),
                ("drop_events", "INTEGER NOT NULL DEFAULT 0"),
                ("attempt_events", "INTEGER NOT NULL DEFAULT 0"),
                ("recovery_events", "INTEGER NOT NULL DEFAULT 0"),
                ("failure_events", "INTEGER NOT NULL DEFAULT 0"),
                ("exact_scan_events", "INTEGER NOT NULL DEFAULT 0"),
                ("recovery_scan_events", "INTEGER NOT NULL DEFAULT 0"),
            ];
            for (col, ddl) in pre_migrations {
                if !existing_cols.contains(col) {
                    conn.execute(
                        &format!("ALTER TABLE recovery_blocks ADD COLUMN {col} {ddl}"),
                        [],
                    )?;
                }
            }

            // Migrate single-chain recovery_blocks -> composite PRIMARY KEY (chain_id, block_number)
            // inside one atomic SQLite transaction, assigning legacy rows to Base Mainnet (8453).
            if !existing_cols.contains("chain_id") {
                conn.execute_batch(
                    "BEGIN;
                     ALTER TABLE recovery_blocks RENAME TO recovery_blocks_legacy;
                     CREATE TABLE recovery_blocks (
                         chain_id INTEGER NOT NULL DEFAULT 8453,
                         block_number INTEGER NOT NULL,
                         observed INTEGER NOT NULL DEFAULT 1,
                         realtime_scanned INTEGER NOT NULL DEFAULT 0,
                         recovery_scanned INTEGER NOT NULL DEFAULT 0,
                         discovered INTEGER NOT NULL DEFAULT 0,
                         enqueued INTEGER NOT NULL DEFAULT 0,
                         dropped INTEGER NOT NULL DEFAULT 0,
                         attempted INTEGER NOT NULL DEFAULT 0,
                         recovered INTEGER NOT NULL DEFAULT 0,
                         failed INTEGER NOT NULL DEFAULT 0,
                         permanently_unrecovered INTEGER NOT NULL DEFAULT 0,
                         enqueue_events INTEGER NOT NULL DEFAULT 0,
                         drop_events INTEGER NOT NULL DEFAULT 0,
                         attempt_events INTEGER NOT NULL DEFAULT 0,
                         recovery_events INTEGER NOT NULL DEFAULT 0,
                         failure_events INTEGER NOT NULL DEFAULT 0,
                         exact_scan_events INTEGER NOT NULL DEFAULT 0,
                         recovery_scan_events INTEGER NOT NULL DEFAULT 0,
                         updated_at_utc TEXT NOT NULL,
                         PRIMARY KEY (chain_id, block_number)
                     );
                     INSERT INTO recovery_blocks (
                         chain_id, block_number, observed, realtime_scanned, recovery_scanned,
                         discovered, enqueued, dropped, attempted, recovered, failed,
                         permanently_unrecovered, enqueue_events, drop_events, attempt_events,
                         recovery_events, failure_events, exact_scan_events, recovery_scan_events,
                         updated_at_utc
                     )
                     SELECT
                         8453, block_number, observed, realtime_scanned, recovery_scanned,
                         discovered, enqueued, dropped, attempted, recovered, failed,
                         permanently_unrecovered, enqueue_events, drop_events, attempt_events,
                         recovery_events, failure_events, exact_scan_events, recovery_scan_events,
                         updated_at_utc
                     FROM recovery_blocks_legacy;
                     DROP TABLE recovery_blocks_legacy;
                     COMMIT;",
                )?;
            }
        } else {
            conn.execute(
                "CREATE TABLE IF NOT EXISTS recovery_blocks (
                    chain_id INTEGER NOT NULL DEFAULT 8453,
                    block_number INTEGER NOT NULL,
                    observed INTEGER NOT NULL DEFAULT 1,
                    realtime_scanned INTEGER NOT NULL DEFAULT 0,
                    recovery_scanned INTEGER NOT NULL DEFAULT 0,
                    discovered INTEGER NOT NULL DEFAULT 0,
                    enqueued INTEGER NOT NULL DEFAULT 0,
                    dropped INTEGER NOT NULL DEFAULT 0,
                    attempted INTEGER NOT NULL DEFAULT 0,
                    recovered INTEGER NOT NULL DEFAULT 0,
                    failed INTEGER NOT NULL DEFAULT 0,
                    permanently_unrecovered INTEGER NOT NULL DEFAULT 0,
                    enqueue_events INTEGER NOT NULL DEFAULT 0,
                    drop_events INTEGER NOT NULL DEFAULT 0,
                    attempt_events INTEGER NOT NULL DEFAULT 0,
                    recovery_events INTEGER NOT NULL DEFAULT 0,
                    failure_events INTEGER NOT NULL DEFAULT 0,
                    exact_scan_events INTEGER NOT NULL DEFAULT 0,
                    recovery_scan_events INTEGER NOT NULL DEFAULT 0,
                    updated_at_utc TEXT NOT NULL,
                    PRIMARY KEY (chain_id, block_number)
                )",
                [],
            )?;
        }

        conn.execute(
            "CREATE TABLE IF NOT EXISTS recovery_sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                status TEXT NOT NULL,
                source_commit TEXT NOT NULL,
                started_at_utc TEXT NOT NULL,
                ended_at_utc TEXT
            )",
            [],
        )?;

        // Migrate legacy Phase 0.6.14 recovery_events (lacking chain_id or composite uniqueness)
        let has_events_table: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='recovery_events'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if has_events_table {
            let mut stmt = conn.prepare("PRAGMA table_info(recovery_events)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            if !cols.iter().any(|c| c == "chain_id") {
                conn.execute_batch(
                    "BEGIN;
                     ALTER TABLE recovery_events RENAME TO recovery_events_legacy;
                     CREATE TABLE recovery_events (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         chain_id INTEGER NOT NULL DEFAULT 8453,
                         session_id INTEGER NOT NULL,
                         event_key TEXT NOT NULL,
                         block_number INTEGER NOT NULL,
                         transition TEXT NOT NULL,
                         created_at_utc TEXT NOT NULL,
                         UNIQUE(chain_id, session_id, event_key)
                     );
                     INSERT INTO recovery_events (id, chain_id, session_id, event_key, block_number, transition, created_at_utc)
                     SELECT id, 8453, session_id, event_key, block_number, transition, created_at_utc FROM recovery_events_legacy;
                     DROP TABLE recovery_events_legacy;
                     COMMIT;",
                )?;
            }
        } else {
            conn.execute(
                "CREATE TABLE IF NOT EXISTS recovery_events (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    chain_id INTEGER NOT NULL DEFAULT 8453,
                    session_id INTEGER NOT NULL,
                    event_key TEXT NOT NULL,
                    block_number INTEGER NOT NULL,
                    transition TEXT NOT NULL,
                    created_at_utc TEXT NOT NULL,
                    UNIQUE(chain_id, session_id, event_key)
                )",
                [],
            )?;
        }

        Ok(Self { conn })
    }

    /// Starts a durable session, classifying any prior `ACTIVE` sessions as `UNCLEAN_INTERRUPTED`.
    pub fn start_session(&self, source_commit: &str) -> Result<SessionStartResult> {
        let now = Utc::now().to_rfc3339();
        let prior_unclean = self.conn.execute(
            "UPDATE recovery_sessions
             SET status = 'UNCLEAN_INTERRUPTED', ended_at_utc = ?1
             WHERE status = 'ACTIVE'",
            params![now],
        )? as u64;

        self.conn.execute(
            "INSERT INTO recovery_sessions (status, source_commit, started_at_utc)
             VALUES ('ACTIVE', ?1, ?2)",
            params![source_commit, now],
        )?;
        let session_id = self.conn.last_insert_rowid();
        Ok(SessionStartResult {
            session_id,
            prior_unclean_sessions: prior_unclean,
        })
    }

    /// Marks the given durable session as cleanly shut down.
    pub fn finish_session_clean(&self, session_id: i64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE recovery_sessions
             SET status = 'CLEAN_SHUTDOWN', ended_at_utc = ?1
             WHERE id = ?2",
            params![now, session_id],
        )?;
        Ok(())
    }

    /// Returns total number of sessions classified as `UNCLEAN_INTERRUPTED`.
    pub fn unclean_session_count(&self) -> Result<u64> {
        let cnt: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM recovery_sessions WHERE status = 'UNCLEAN_INTERRUPTED'",
            [],
            |r| r.get(0),
        )?;
        Ok(cnt as u64)
    }

    /// Returns total number of persisted rows in `recovery_events`.
    pub fn event_count(&self) -> Result<u64> {
        let cnt: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM recovery_events", [], |r| r.get(0))?;
        Ok(cnt as u64)
    }

    /// Atomically inserts an idempotent event into `recovery_events` and applies the corresponding
    /// `recovery_blocks` transition inside a single SQLite transaction.
    ///
    /// - Unsupported transition names return `Err(...)` before any write.
    /// - Duplicate `(chain_id, session_id, event_key)` inserts are ignored and return `Ok(false)`.
    /// - Any `recovery_blocks` update failure rolls back the `recovery_events` insert.
    pub fn record_idempotent_transition_for_chain(
        &self,
        chain_id: u64,
        session_id: i64,
        event_key: &str,
        block_number: u64,
        transition: &str,
    ) -> Result<bool> {
        let chain_i64 = to_sqlite_i64(chain_id, "chain_id")?;
        let blk_i64 = to_sqlite_i64(block_number, "block_number")?;
        if !matches!(
            transition,
            "EXACT_SCANNED"
                | "RECOVERY_EXACT_SCANNED"
                | "ENQUEUED"
                | "DROPPED"
                | "ATTEMPTED"
                | "RECOVERED"
                | "FAILED"
                | "GAP_UNRECOVERED"
        ) {
            return Err(anyhow::anyhow!(
                "Unsupported recovery transition: {transition}"
            ));
        }

        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO recovery_events (chain_id, session_id, event_key, block_number, transition, created_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![chain_i64, session_id, event_key, blk_i64, transition, now],
        )?;
        if inserted == 0 {
            tx.commit()?;
            return Ok(false);
        }
        Self::apply_transition_on_conn(&tx, chain_id, block_number, transition)?;
        tx.commit()?;
        Ok(true)
    }

    /// Convenience wrapper defaulting to Base Mainnet (`chain_id = 8453`).
    pub fn record_idempotent_transition(
        &self,
        session_id: i64,
        event_key: &str,
        block_number: u64,
        transition: &str,
    ) -> Result<bool> {
        self.record_idempotent_transition_for_chain(
            8453,
            session_id,
            event_key,
            block_number,
            transition,
        )
    }

    /// Returns chain- and session-scoped unique-block counts from `recovery_events` for apples-to-apples
    /// reconciliation against per-session in-memory `LatencyTelemetryAggregator` lifetime unique counters.
    pub fn session_unique_summary(
        &self,
        chain_id: u64,
        session_id: i64,
    ) -> Result<SessionUniqueSummary> {
        let chain_i64 = to_sqlite_i64(chain_id, "chain_id")?;
        let count_for = |tr: &str| -> Result<u64> {
            let v: i64 = self.conn.query_row(
                "SELECT COUNT(DISTINCT block_number) FROM recovery_events WHERE chain_id = ?1 AND session_id = ?2 AND transition = ?3",
                params![chain_i64, session_id, tr],
                |r| r.get(0),
            )?;
            Ok(v as u64)
        };
        let exact_total: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT block_number) FROM recovery_events WHERE chain_id = ?1 AND session_id = ?2 AND transition IN ('EXACT_SCANNED', 'RECOVERY_EXACT_SCANNED')",
            params![chain_i64, session_id],
            |r| r.get(0),
        )?;
        Ok(SessionUniqueSummary {
            exact_scanned_blocks: exact_total as u64,
            realtime_exact_scanned_blocks: count_for("EXACT_SCANNED")?,
            recovery_exact_scanned_blocks: count_for("RECOVERY_EXACT_SCANNED")?,
            enqueued_blocks: count_for("ENQUEUED")?,
            dropped_blocks: count_for("DROPPED")?,
            recovered_blocks: count_for("RECOVERED")?,
            failed_blocks: count_for("FAILED")?,
        })
    }

    /// Reconciles chain- and session-scoped durable unique-block counts against per-session in-memory
    /// lifetime unique-block counters in BOTH directions (`durable < in_memory` and `durable > in_memory`).
    /// Unavailable (`None`) in-memory counters are explicitly flagged rather than treated as zero.
    /// Never overwrites durable data.
    pub fn reconcile_in_memory(
        &self,
        chain_id: u64,
        session_id: i64,
        in_memory_exact_unique: Option<u64>,
        in_memory_enqueued_unique: Option<u64>,
        in_memory_recovered_unique: Option<u64>,
        in_memory_failed_unique: Option<u64>,
    ) -> Result<DurableReconciliationReport> {
        let dur = self.session_unique_summary(chain_id, session_id)?;
        let mut discrepancies = Vec::new();
        let mut check_pair =
            |name: &str, durable_val: u64, in_mem_opt: Option<u64>| match in_mem_opt {
                None => discrepancies.push(format!(
                "{name}: in-memory counter unavailable (durable={durable_val}, not treated as 0)"
            )),
                Some(in_mem_val) if durable_val < in_mem_val => discrepancies.push(format!(
                    "{name}: durable ({durable_val}) < in_memory ({in_mem_val})"
                )),
                Some(in_mem_val) if durable_val > in_mem_val => discrepancies.push(format!(
                    "{name}: durable ({durable_val}) > in_memory ({in_mem_val})"
                )),
                Some(_) => {}
            };
        check_pair(
            "exact_scanned_unique_blocks",
            dur.exact_scanned_blocks,
            in_memory_exact_unique,
        );
        check_pair(
            "recovery_enqueued_unique_blocks",
            dur.enqueued_blocks,
            in_memory_enqueued_unique,
        );
        check_pair(
            "recovery_succeeded_unique_blocks",
            dur.recovered_blocks,
            in_memory_recovered_unique,
        );
        check_pair(
            "recovery_failed_unique_blocks",
            dur.failed_blocks,
            in_memory_failed_unique,
        );

        Ok(DurableReconciliationReport {
            in_sync: discrepancies.is_empty(),
            discrepancies,
        })
    }

    fn apply_transition_on_conn(
        conn: &Connection,
        chain_id: u64,
        block_number: u64,
        transition: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let ch = to_sqlite_i64(chain_id, "chain_id")?;
        let blk = to_sqlite_i64(block_number, "block_number")?;
        match transition {
            "ENQUEUED" => {
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, discovered, enqueued, enqueue_events, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 1, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        discovered = 1,
                        enqueued = 1,
                        enqueue_events = recovery_blocks.enqueue_events + 1,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            "DROPPED" => {
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, discovered, dropped, permanently_unrecovered, drop_events, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 1, 1, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        discovered = 1,
                        dropped = 1,
                        drop_events = recovery_blocks.drop_events + 1,
                        permanently_unrecovered = CASE WHEN recovery_blocks.recovered = 1 OR recovery_blocks.realtime_scanned = 1 THEN 0 ELSE 1 END,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            "ATTEMPTED" => {
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, discovered, attempted, attempt_events, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 1, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        discovered = 1,
                        attempted = 1,
                        attempt_events = recovery_blocks.attempt_events + 1,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            "RECOVERED" => {
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, discovered, attempted, recovered, failed, permanently_unrecovered, recovery_events, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 1, 1, 0, 0, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        discovered = 1,
                        attempted = 1,
                        recovered = 1,
                        failed = 0,
                        permanently_unrecovered = 0,
                        recovery_events = recovery_blocks.recovery_events + 1,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            "FAILED" => {
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, discovered, attempted, failed, permanently_unrecovered, failure_events, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 1, 1, 1, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        discovered = 1,
                        attempted = 1,
                        failure_events = recovery_blocks.failure_events + 1,
                        failed = CASE WHEN recovery_blocks.recovered = 1 OR recovery_blocks.realtime_scanned = 1 THEN 0 ELSE 1 END,
                        permanently_unrecovered = CASE WHEN recovery_blocks.recovered = 1 OR recovery_blocks.realtime_scanned = 1 THEN 0 ELSE 1 END,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            "GAP_UNRECOVERED" => {
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, discovered, permanently_unrecovered, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        discovered = 1,
                        permanently_unrecovered = CASE WHEN recovery_blocks.recovered = 1 OR recovery_blocks.realtime_scanned = 1 THEN 0 ELSE 1 END,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            "EXACT_SCANNED" => {
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, realtime_scanned, failed, permanently_unrecovered, exact_scan_events, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 0, 0, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        realtime_scanned = 1,
                        failed = 0,
                        permanently_unrecovered = 0,
                        exact_scan_events = recovery_blocks.exact_scan_events + 1,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            "RECOVERY_EXACT_SCANNED" => {
                // Recovery scan is tracked distinctly from realtime_scanned and does NOT clear failed state
                // by itself (RECOVERED via RecoveryOutcome is responsible for clearing failed state).
                conn.execute(
                    "INSERT INTO recovery_blocks (chain_id, block_number, observed, recovery_scanned, recovery_scan_events, updated_at_utc)
                     VALUES (?1, ?2, 1, 1, 1, ?3)
                     ON CONFLICT(chain_id, block_number) DO UPDATE SET
                        observed = 1,
                        recovery_scanned = 1,
                        recovery_scan_events = recovery_blocks.recovery_scan_events + 1,
                        updated_at_utc = excluded.updated_at_utc",
                    params![ch, blk, now],
                )?;
            }
            other => return Err(anyhow::anyhow!("Unsupported recovery transition: {other}")),
        }
        Ok(())
    }

    pub fn mark_enqueued(&self, block_number: u64) -> Result<()> {
        Self::apply_transition_on_conn(&self.conn, 8453, block_number, "ENQUEUED")
    }

    pub fn mark_dropped(&self, block_number: u64) -> Result<()> {
        Self::apply_transition_on_conn(&self.conn, 8453, block_number, "DROPPED")
    }

    pub fn mark_attempted(&self, block_number: u64) -> Result<()> {
        Self::apply_transition_on_conn(&self.conn, 8453, block_number, "ATTEMPTED")
    }

    pub fn mark_recovered(&self, block_number: u64) -> Result<()> {
        Self::apply_transition_on_conn(&self.conn, 8453, block_number, "RECOVERED")
    }

    pub fn mark_failed(&self, block_number: u64) -> Result<()> {
        Self::apply_transition_on_conn(&self.conn, 8453, block_number, "FAILED")
    }

    pub fn mark_gap_unrecovered(&self, block_number: u64) -> Result<()> {
        Self::apply_transition_on_conn(&self.conn, 8453, block_number, "GAP_UNRECOVERED")
    }

    pub fn mark_exact_scanned(&self, block_number: u64) -> Result<()> {
        Self::apply_transition_on_conn(&self.conn, 8453, block_number, "EXACT_SCANNED")
    }

    pub fn summary_for_chain(&self, chain_id: u64) -> Result<DurableRecoverySummary> {
        let ch = to_sqlite_i64(chain_id, "chain_id")?;
        let s = self.conn.query_row(
            "SELECT
                COALESCE(SUM(observed), 0),
                COALESCE(SUM(realtime_scanned), 0),
                COALESCE(SUM(recovery_scanned), 0),
                COALESCE(SUM(discovered), 0),
                COALESCE(SUM(enqueued), 0),
                COALESCE(SUM(dropped), 0),
                COALESCE(SUM(attempted), 0),
                COALESCE(SUM(recovered), 0),
                COALESCE(SUM(failed), 0),
                COALESCE(SUM(permanently_unrecovered), 0),
                COALESCE(SUM(enqueue_events), 0),
                COALESCE(SUM(drop_events), 0),
                COALESCE(SUM(attempt_events), 0),
                COALESCE(SUM(recovery_events), 0),
                COALESCE(SUM(failure_events), 0),
                COALESCE(SUM(exact_scan_events), 0),
                COALESCE(SUM(recovery_scan_events), 0)
             FROM recovery_blocks
             WHERE chain_id = ?1",
            params![ch],
            |r| {
                Ok(DurableRecoverySummary {
                    observed_blocks: r.get::<_, i64>(0)? as u64,
                    realtime_scanned_blocks: r.get::<_, i64>(1)? as u64,
                    recovery_scanned_blocks: r.get::<_, i64>(2)? as u64,
                    discovered: r.get::<_, i64>(3)? as u64,
                    enqueued: r.get::<_, i64>(4)? as u64,
                    dropped: r.get::<_, i64>(5)? as u64,
                    attempted: r.get::<_, i64>(6)? as u64,
                    recovered: r.get::<_, i64>(7)? as u64,
                    failed: r.get::<_, i64>(8)? as u64,
                    permanently_unrecovered: r.get::<_, i64>(9)? as u64,
                    enqueue_events: r.get::<_, i64>(10)? as u64,
                    drop_events: r.get::<_, i64>(11)? as u64,
                    attempt_events: r.get::<_, i64>(12)? as u64,
                    recovery_events: r.get::<_, i64>(13)? as u64,
                    failure_events: r.get::<_, i64>(14)? as u64,
                    exact_scan_events: r.get::<_, i64>(15)? as u64,
                    recovery_scan_events: r.get::<_, i64>(16)? as u64,
                })
            },
        )?;
        Ok(s)
    }

    pub fn summary(&self) -> Result<DurableRecoverySummary> {
        let s = self.conn.query_row(
            "SELECT
                COALESCE(SUM(observed), 0),
                COALESCE(SUM(realtime_scanned), 0),
                COALESCE(SUM(recovery_scanned), 0),
                COALESCE(SUM(discovered), 0),
                COALESCE(SUM(enqueued), 0),
                COALESCE(SUM(dropped), 0),
                COALESCE(SUM(attempted), 0),
                COALESCE(SUM(recovered), 0),
                COALESCE(SUM(failed), 0),
                COALESCE(SUM(permanently_unrecovered), 0),
                COALESCE(SUM(enqueue_events), 0),
                COALESCE(SUM(drop_events), 0),
                COALESCE(SUM(attempt_events), 0),
                COALESCE(SUM(recovery_events), 0),
                COALESCE(SUM(failure_events), 0),
                COALESCE(SUM(exact_scan_events), 0),
                COALESCE(SUM(recovery_scan_events), 0)
             FROM recovery_blocks",
            [],
            |r| {
                Ok(DurableRecoverySummary {
                    observed_blocks: r.get::<_, i64>(0)? as u64,
                    realtime_scanned_blocks: r.get::<_, i64>(1)? as u64,
                    recovery_scanned_blocks: r.get::<_, i64>(2)? as u64,
                    discovered: r.get::<_, i64>(3)? as u64,
                    enqueued: r.get::<_, i64>(4)? as u64,
                    dropped: r.get::<_, i64>(5)? as u64,
                    attempted: r.get::<_, i64>(6)? as u64,
                    recovered: r.get::<_, i64>(7)? as u64,
                    failed: r.get::<_, i64>(8)? as u64,
                    permanently_unrecovered: r.get::<_, i64>(9)? as u64,
                    enqueue_events: r.get::<_, i64>(10)? as u64,
                    drop_events: r.get::<_, i64>(11)? as u64,
                    attempt_events: r.get::<_, i64>(12)? as u64,
                    recovery_events: r.get::<_, i64>(13)? as u64,
                    failure_events: r.get::<_, i64>(14)? as u64,
                    exact_scan_events: r.get::<_, i64>(15)? as u64,
                    recovery_scan_events: r.get::<_, i64>(16)? as u64,
                })
            },
        )?;
        Ok(s)
    }
}
