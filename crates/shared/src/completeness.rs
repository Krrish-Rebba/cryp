use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Canonical data provenance classification (Master Directive Section 5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataProvenance {
    HistoricallyObserved,
    HistoricallyReconstructed,
    Estimated,
    ConfiguredAssumption,
    Unknown,
}

impl DataProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            DataProvenance::HistoricallyObserved => "HistoricallyObserved",
            DataProvenance::HistoricallyReconstructed => "HistoricallyReconstructed",
            DataProvenance::Estimated => "Estimated",
            DataProvenance::ConfiguredAssumption => "ConfiguredAssumption",
            DataProvenance::Unknown => "Unknown",
        }
    }
}

/// Confidence level assigned to a collected dataset or block range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataConfidence {
    High,
    Medium,
    Low,
    Unusable,
}

impl DataConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            DataConfidence::High => "HIGH",
            DataConfidence::Medium => "MEDIUM",
            DataConfidence::Low => "LOW",
            DataConfidence::Unusable => "UNUSABLE",
        }
    }
}

/// Overall completeness classification for a chain/block-range dataset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompletenessStatus {
    Complete,
    Partial,
    Incomplete,
}

impl CompletenessStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CompletenessStatus::Complete => "COMPLETE",
            CompletenessStatus::Partial => "PARTIAL",
            CompletenessStatus::Incomplete => "INCOMPLETE",
        }
    }
}

/// Distinct RPC/data failure taxonomy separating archive/pruning issues from transient transport/rate-limit errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataFailureKind {
    ArchiveUnavailable,
    StatePruned,
    RateLimited,
    TransportError,
    ProviderUnsupported,
    UnknownRpcError,
}

impl DataFailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DataFailureKind::ArchiveUnavailable => "ARCHIVE_UNAVAILABLE",
            DataFailureKind::StatePruned => "STATE_PRUNED",
            DataFailureKind::RateLimited => "RATE_LIMITED",
            DataFailureKind::TransportError => "TRANSPORT_ERROR",
            DataFailureKind::ProviderUnsupported => "PROVIDER_UNSUPPORTED",
            DataFailureKind::UnknownRpcError => "UNKNOWN_RPC_ERROR",
        }
    }
}

/// Classifies an RPC/provider error string into a distinct failure category.
pub fn classify_data_failure(err_msg: &str) -> DataFailureKind {
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("pruned")
        || lower.contains("old data not available")
        || lower.contains("distance to target block exceeds")
    {
        DataFailureKind::StatePruned
    } else if lower.contains("missing trie node")
        || lower.contains("header not found")
        || lower.contains("state not available")
        || lower.contains("historical state")
        || lower.contains("archive")
    {
        DataFailureKind::ArchiveUnavailable
    } else if lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("compute units")
    {
        DataFailureKind::RateLimited
    } else if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("eof")
        || lower.contains("reset")
        || lower.contains("dns")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
    {
        DataFailureKind::TransportError
    } else if lower.contains("-32701")
        || lower.contains("specify an address")
        || lower.contains("unsupported method")
        || lower.contains("-32601")
    {
        DataFailureKind::ProviderUnsupported
    } else {
        DataFailureKind::UnknownRpcError
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureBreakdown {
    pub archive_unavailable: u64,
    pub state_pruned: u64,
    pub rate_limited: u64,
    pub transport_errors: u64,
    pub provider_unsupported: u64,
    pub unknown_errors: u64,
}

impl FailureBreakdown {
    pub fn record(&mut self, kind: DataFailureKind) {
        match kind {
            DataFailureKind::ArchiveUnavailable => self.archive_unavailable += 1,
            DataFailureKind::StatePruned => self.state_pruned += 1,
            DataFailureKind::RateLimited => self.rate_limited += 1,
            DataFailureKind::TransportError => self.transport_errors += 1,
            DataFailureKind::ProviderUnsupported => self.provider_unsupported += 1,
            DataFailureKind::UnknownRpcError => self.unknown_errors += 1,
        }
    }

    pub fn total(&self) -> u64 {
        self.archive_unavailable
            + self.state_pruned
            + self.rate_limited
            + self.transport_errors
            + self.provider_unsupported
            + self.unknown_errors
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockCoverageMetrics {
    pub chain_id: u64,
    pub from_block: u64,
    pub to_block: u64,
    pub expected_blocks: u64,
    pub observed_blocks: u64,
    pub missing_blocks: u64,
    pub delayed_blocks: u64,
    pub unrecovered_blocks: u64,
}

impl BlockCoverageMetrics {
    pub fn from_observed_sets(
        chain_id: u64,
        from_block: u64,
        to_block: u64,
        observed: &BTreeSet<u64>,
        delayed: &BTreeSet<u64>,
        unrecovered: &BTreeSet<u64>,
    ) -> Result<Self> {
        if to_block < from_block {
            bail!("Invalid block range: to_block ({to_block}) < from_block ({from_block})");
        }
        let expected_blocks = to_block - from_block + 1;
        let observed_in_range = observed
            .range(from_block..=to_block)
            .count() as u64;
        let delayed_in_range = delayed
            .range(from_block..=to_block)
            .count() as u64;
        let unrecovered_in_range = unrecovered
            .range(from_block..=to_block)
            .count() as u64;
        let missing_blocks = expected_blocks.saturating_sub(observed_in_range);
        Ok(Self {
            chain_id,
            from_block,
            to_block,
            expected_blocks,
            observed_blocks: observed_in_range,
            missing_blocks,
            delayed_blocks: delayed_in_range,
            unrecovered_blocks: unrecovered_in_range,
        })
    }

    pub fn coverage_ratio(&self) -> f64 {
        if self.expected_blocks == 0 {
            return 0.0;
        }
        (self.observed_blocks as f64 / self.expected_blocks as f64).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChainCompletenessReport {
    pub chain_id: u64,
    pub dataset_kind: String,
    pub coverage: BlockCoverageMetrics,
    pub failures: FailureBreakdown,
    pub provenance: DataProvenance,
    pub confidence: DataConfidence,
    pub completeness_status: CompletenessStatus,
}

impl ChainCompletenessReport {
    pub fn evaluate(
        dataset_kind: &str,
        coverage: BlockCoverageMetrics,
        failures: FailureBreakdown,
        provenance: DataProvenance,
    ) -> Self {
        let ratio = coverage.coverage_ratio();
        let total_failures = failures.total();

        let completeness_status = if coverage.expected_blocks > 0
            && coverage.missing_blocks == 0
            && coverage.unrecovered_blocks == 0
            && total_failures == 0
        {
            CompletenessStatus::Complete
        } else if coverage.observed_blocks > 0 {
            CompletenessStatus::Partial
        } else {
            CompletenessStatus::Incomplete
        };

        let confidence = if coverage.expected_blocks == 0
            || coverage.observed_blocks == 0
            || provenance == DataProvenance::Unknown
        {
            DataConfidence::Unusable
        } else if completeness_status == CompletenessStatus::Complete
            && matches!(
                provenance,
                DataProvenance::HistoricallyObserved | DataProvenance::HistoricallyReconstructed
            )
        {
            DataConfidence::High
        } else if ratio >= 0.95
            && coverage.unrecovered_blocks == 0
            && failures.archive_unavailable == 0
            && failures.state_pruned == 0
        {
            DataConfidence::Medium
        } else {
            DataConfidence::Low
        };

        Self {
            chain_id: coverage.chain_id,
            dataset_kind: dataset_kind.to_string(),
            coverage,
            failures,
            provenance,
            confidence,
            completeness_status,
        }
    }

    pub fn summary_line(&self) -> String {
        format!(
            "chain={} dataset={} range={}..={} expected={} observed={} missing={} delayed={} unrecovered={} coverage={:.2}% status={} confidence={} provenance={} failures(archive={},pruned={},rate_limit={},transport={},unsupported={},unknown={})",
            self.chain_id,
            self.dataset_kind,
            self.coverage.from_block,
            self.coverage.to_block,
            self.coverage.expected_blocks,
            self.coverage.observed_blocks,
            self.coverage.missing_blocks,
            self.coverage.delayed_blocks,
            self.coverage.unrecovered_blocks,
            self.coverage.coverage_ratio() * 100.0,
            self.completeness_status.as_str(),
            self.confidence.as_str(),
            self.provenance.as_str(),
            self.failures.archive_unavailable,
            self.failures.state_pruned,
            self.failures.rate_limited,
            self.failures.transport_errors,
            self.failures.provider_unsupported,
            self.failures.unknown_errors,
        )
    }
}

fn to_i64(val: u64, field: &str) -> Result<i64> {
    i64::try_from(val).map_err(|_| anyhow!("{field}={val} exceeds SQLite i64::MAX"))
}

/// Durable SQLite store for Phase 0.7.0 acquisition checkpoints, block gaps, and completeness reports.
pub struct DataCompletenessStore {
    conn: Connection,
}

impl DataCompletenessStore {
    pub fn new(db_path: &str) -> Result<Self> {
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS acquisition_checkpoints (
                chain_id INTEGER NOT NULL,
                dataset_kind TEXT NOT NULL,
                range_start INTEGER NOT NULL,
                range_end INTEGER NOT NULL,
                last_completed_block INTEGER NOT NULL,
                status TEXT NOT NULL,
                updated_at_utc TEXT NOT NULL,
                PRIMARY KEY (chain_id, dataset_kind, range_start, range_end)
            );
            CREATE TABLE IF NOT EXISTS completeness_reports (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                chain_id INTEGER NOT NULL,
                dataset_kind TEXT NOT NULL,
                from_block INTEGER NOT NULL,
                to_block INTEGER NOT NULL,
                expected_blocks INTEGER NOT NULL,
                observed_blocks INTEGER NOT NULL,
                missing_blocks INTEGER NOT NULL,
                delayed_blocks INTEGER NOT NULL,
                unrecovered_blocks INTEGER NOT NULL,
                archive_unavailable INTEGER NOT NULL,
                state_pruned INTEGER NOT NULL,
                rate_limited INTEGER NOT NULL,
                transport_errors INTEGER NOT NULL,
                provider_unsupported INTEGER NOT NULL,
                unknown_errors INTEGER NOT NULL,
                provenance TEXT NOT NULL,
                confidence TEXT NOT NULL,
                completeness_status TEXT NOT NULL,
                created_at_utc TEXT NOT NULL
            );",
        )?;
        Ok(Self { conn })
    }

    /// Returns the next block to fetch when resuming an acquisition range, or `None` if already `COMPLETE`.
    pub fn next_resume_block(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
    ) -> Result<Option<u64>> {
        if range_end < range_start {
            bail!("Invalid range: {range_start}..={range_end}");
        }
        let ch = to_i64(chain_id, "chain_id")?;
        let rs = to_i64(range_start, "range_start")?;
        let re = to_i64(range_end, "range_end")?;

        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT last_completed_block, status
                 FROM acquisition_checkpoints
                 WHERE chain_id = ?1 AND dataset_kind = ?2 AND range_start = ?3 AND range_end = ?4",
                params![ch, dataset_kind, rs, re],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();

        match row {
            None => Ok(Some(range_start)),
            Some((_, status)) if status == "COMPLETE" => Ok(None),
            Some((last_blk, _)) => {
                let next = (last_blk as u64).saturating_add(1);
                if next > range_end {
                    Ok(None)
                } else {
                    Ok(Some(next))
                }
            }
        }
    }

    pub fn record_checkpoint_progress(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
        last_completed_block: u64,
        status: &str,
    ) -> Result<()> {
        if range_end < range_start || last_completed_block < range_start || last_completed_block > range_end {
            bail!("Checkpoint block {last_completed_block} outside range {range_start}..={range_end}");
        }
        let ch = to_i64(chain_id, "chain_id")?;
        let rs = to_i64(range_start, "range_start")?;
        let re = to_i64(range_end, "range_end")?;
        let lcb = to_i64(last_completed_block, "last_completed_block")?;
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO acquisition_checkpoints (chain_id, dataset_kind, range_start, range_end, last_completed_block, status, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(chain_id, dataset_kind, range_start, range_end) DO UPDATE SET
                last_completed_block = MAX(acquisition_checkpoints.last_completed_block, excluded.last_completed_block),
                status = excluded.status,
                updated_at_utc = excluded.updated_at_utc",
            params![ch, dataset_kind, rs, re, lcb, status, now],
        )?;
        Ok(())
    }

    pub fn save_report(&self, r: &ChainCompletenessReport) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO completeness_reports (
                chain_id, dataset_kind, from_block, to_block, expected_blocks, observed_blocks,
                missing_blocks, delayed_blocks, unrecovered_blocks, archive_unavailable, state_pruned,
                rate_limited, transport_errors, provider_unsupported, unknown_errors,
                provenance, confidence, completeness_status, created_at_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                to_i64(r.chain_id, "chain_id")?,
                r.dataset_kind,
                to_i64(r.coverage.from_block, "from_block")?,
                to_i64(r.coverage.to_block, "to_block")?,
                to_i64(r.coverage.expected_blocks, "expected_blocks")?,
                to_i64(r.coverage.observed_blocks, "observed_blocks")?,
                to_i64(r.coverage.missing_blocks, "missing_blocks")?,
                to_i64(r.coverage.delayed_blocks, "delayed_blocks")?,
                to_i64(r.coverage.unrecovered_blocks, "unrecovered_blocks")?,
                to_i64(r.failures.archive_unavailable, "archive_unavailable")?,
                to_i64(r.failures.state_pruned, "state_pruned")?,
                to_i64(r.failures.rate_limited, "rate_limited")?,
                to_i64(r.failures.transport_errors, "transport_errors")?,
                to_i64(r.failures.provider_unsupported, "provider_unsupported")?,
                to_i64(r.failures.unknown_errors, "unknown_errors")?,
                r.provenance.as_str(),
                r.confidence.as_str(),
                r.completeness_status.as_str(),
                now,
            ],
        )?;
        Ok(())
    }

    pub fn report_count(&self) -> Result<u64> {
        let cnt: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM completeness_reports", [], |r| r.get(0))?;
        Ok(cnt as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_failure_classification_distinguishes_archive_pruned_rate_limit_transport() {
        assert_eq!(
            classify_data_failure("execution error: missing trie node 0xabc"),
            DataFailureKind::ArchiveUnavailable
        );
        assert_eq!(
            classify_data_failure("state has been pruned; distance to target block exceeds limit"),
            DataFailureKind::StatePruned
        );
        assert_eq!(
            classify_data_failure("HTTP 429 Too Many Requests: compute units exceeded"),
            DataFailureKind::RateLimited
        );
        assert_eq!(
            classify_data_failure("request timed out / connection reset by peer"),
            DataFailureKind::TransportError
        );
        assert_eq!(
            classify_data_failure("-32701: Please specify an address in your request"),
            DataFailureKind::ProviderUnsupported
        );
    }

    #[test]
    fn test_coverage_confidence_and_fail_closed_completeness() {
        let observed: BTreeSet<u64> = (100..=109).collect();
        let empty = BTreeSet::new();
        let cov_full = BlockCoverageMetrics::from_observed_sets(8453, 100, 109, &observed, &empty, &empty).unwrap();
        assert_eq!(cov_full.expected_blocks, 10);
        assert_eq!(cov_full.missing_blocks, 0);
        assert!((cov_full.coverage_ratio() - 1.0).abs() < 1e-12);

        let r_complete = ChainCompletenessReport::evaluate(
            "base_swaps",
            cov_full.clone(),
            FailureBreakdown::default(),
            DataProvenance::HistoricallyObserved,
        );
        assert_eq!(r_complete.completeness_status, CompletenessStatus::Complete);
        assert_eq!(r_complete.confidence, DataConfidence::High);

        // Even 100% observed blocks with an archive failure must NOT be COMPLETE or HIGH confidence
        let mut fail_arch = FailureBreakdown::default();
        fail_arch.record(DataFailureKind::ArchiveUnavailable);
        let r_arch_fail = ChainCompletenessReport::evaluate(
            "base_swaps",
            cov_full,
            fail_arch,
            DataProvenance::HistoricallyObserved,
        );
        assert_eq!(r_arch_fail.completeness_status, CompletenessStatus::Partial);
        assert_eq!(r_arch_fail.confidence, DataConfidence::Low);

        // Zero observed blocks -> INCOMPLETE + UNUSABLE
        let cov_empty = BlockCoverageMetrics::from_observed_sets(8453, 100, 109, &empty, &empty, &empty).unwrap();
        let r_unusable = ChainCompletenessReport::evaluate(
            "base_swaps",
            cov_empty,
            FailureBreakdown::default(),
            DataProvenance::HistoricallyObserved,
        );
        assert_eq!(r_unusable.completeness_status, CompletenessStatus::Incomplete);
        assert_eq!(r_unusable.confidence, DataConfidence::Unusable);
    }

    #[test]
    fn test_durable_checkpoints_resumable_collection_and_reports() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_completeness_store_test.db");
        let _ = std::fs::remove_file(&db);

        {
            let store = DataCompletenessStore::new(db.to_str().unwrap()).unwrap();
            assert_eq!(store.next_resume_block(8453, "swaps", 1000, 1010).unwrap(), Some(1000));

            store
                .record_checkpoint_progress(8453, "swaps", 1000, 1010, 1004, "IN_PROGRESS")
                .unwrap();
            assert_eq!(store.next_resume_block(8453, "swaps", 1000, 1010).unwrap(), Some(1005));

            // Different chain is independent
            assert_eq!(store.next_resume_block(42161, "swaps", 1000, 1010).unwrap(), Some(1000));

            store
                .record_checkpoint_progress(8453, "swaps", 1000, 1010, 1010, "COMPLETE")
                .unwrap();
            assert_eq!(store.next_resume_block(8453, "swaps", 1000, 1010).unwrap(), None);

            let observed: BTreeSet<u64> = (1000..=1010).collect();
            let cov = BlockCoverageMetrics::from_observed_sets(8453, 1000, 1010, &observed, &BTreeSet::new(), &BTreeSet::new()).unwrap();
            let report = ChainCompletenessReport::evaluate(
                "swaps",
                cov,
                FailureBreakdown::default(),
                DataProvenance::HistoricallyObserved,
            );
            store.save_report(&report).unwrap();
            assert_eq!(store.report_count().unwrap(), 1);
        }

        // Restart: checkpoint & report persist
        {
            let store2 = DataCompletenessStore::new(db.to_str().unwrap()).unwrap();
            assert_eq!(store2.next_resume_block(8453, "swaps", 1000, 1010).unwrap(), None);
            assert_eq!(store2.report_count().unwrap(), 1);
        }

        let _ = std::fs::remove_file(&db);
    }
}
