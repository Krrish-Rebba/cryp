use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use tracing::{error, warn};

/// Sentinel `range_end` used for open-ended live-stream checkpoints so all blocks in a
/// live session share one stable checkpoint key in SQLite.
pub const OPEN_ENDED_RANGE_END: u64 = i64::MAX as u64;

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

/// Validated checkpoint lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckpointStatus {
    InProgress,
    Complete,
    Incomplete,
}

impl CheckpointStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckpointStatus::InProgress => "IN_PROGRESS",
            CheckpointStatus::Complete => "COMPLETE",
            CheckpointStatus::Incomplete => "INCOMPLETE",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "IN_PROGRESS" => Ok(CheckpointStatus::InProgress),
            "COMPLETE" => Ok(CheckpointStatus::Complete),
            "INCOMPLETE" => Ok(CheckpointStatus::Incomplete),
            other => bail!("Invalid checkpoint status in database: {other:?}"),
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
        || lower.contains("transport")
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
            DataFailureKind::ArchiveUnavailable => {
                self.archive_unavailable = self.archive_unavailable.saturating_add(1)
            }
            DataFailureKind::StatePruned => self.state_pruned = self.state_pruned.saturating_add(1),
            DataFailureKind::RateLimited => self.rate_limited = self.rate_limited.saturating_add(1),
            DataFailureKind::TransportError => {
                self.transport_errors = self.transport_errors.saturating_add(1)
            }
            DataFailureKind::ProviderUnsupported => {
                self.provider_unsupported = self.provider_unsupported.saturating_add(1)
            }
            DataFailureKind::UnknownRpcError => {
                self.unknown_errors = self.unknown_errors.saturating_add(1)
            }
        }
    }

    pub fn total(&self) -> u64 {
        self.archive_unavailable
            .saturating_add(self.state_pruned)
            .saturating_add(self.rate_limited)
            .saturating_add(self.transport_errors)
            .saturating_add(self.provider_unsupported)
            .saturating_add(self.unknown_errors)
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
        let expected_blocks = to_block
            .checked_sub(from_block)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| anyhow!("Block range {from_block}..={to_block} overflows u64"))?;
        let observed_in_range = observed.range(from_block..=to_block).count() as u64;
        let delayed_in_range = delayed.range(from_block..=to_block).count() as u64;
        let unrecovered_in_range = unrecovered.range(from_block..=to_block).count() as u64;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RangeSource {
    ExplicitlyRequested,
    ObservedSessionWindow,
}

impl RangeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            RangeSource::ExplicitlyRequested => "EXPLICIT_REQUESTED",
            RangeSource::ObservedSessionWindow => "OBSERVED_SESSION_WINDOW",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChainCompletenessReport {
    pub chain_id: u64,
    pub dataset_kind: String,
    pub range_source: RangeSource,
    pub coverage: BlockCoverageMetrics,
    pub failures: FailureBreakdown,
    pub provenance: DataProvenance,
    pub confidence: DataConfidence,
    pub completeness_status: CompletenessStatus,
}

impl ChainCompletenessReport {
    /// Evaluates completeness fail-closed with `RangeSource::ObservedSessionWindow`.
    pub fn evaluate(
        dataset_kind: &str,
        coverage: BlockCoverageMetrics,
        failures: FailureBreakdown,
        provenance: DataProvenance,
    ) -> Self {
        Self::evaluate_with_range_source(
            dataset_kind,
            RangeSource::ObservedSessionWindow,
            coverage,
            failures,
            provenance,
        )
    }

    /// Evaluates completeness fail-closed:
    /// - `COMPLETE` requires 100% expected coverage with `missing_blocks == 0`,
    ///   `delayed_blocks == 0` (no blocks delayed/recovered late), `unrecovered_blocks == 0`,
    ///   and `failures.total() == 0`.
    pub fn evaluate_with_range_source(
        dataset_kind: &str,
        range_source: RangeSource,
        coverage: BlockCoverageMetrics,
        failures: FailureBreakdown,
        provenance: DataProvenance,
    ) -> Self {
        let ratio = coverage.coverage_ratio();
        let total_failures = failures.total();

        let completeness_status = if coverage.expected_blocks > 0
            && coverage.missing_blocks == 0
            && coverage.delayed_blocks == 0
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
            range_source,
            coverage,
            failures,
            provenance,
            confidence,
            completeness_status,
        }
    }

    pub fn summary_line(&self) -> String {
        format!(
            "chain={} dataset={} range_source={} range={}..={} expected={} observed={} missing={} delayed={} unrecovered={} coverage={:.2}% status={} confidence={} provenance={} failures(archive={},pruned={},rate_limit={},transport={},unsupported={},unknown={})",
            self.chain_id,
            self.dataset_kind,
            self.range_source.as_str(),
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

/// Durable SQLite store for Phase 0.7.0 contiguous acquisition checkpoints and completeness reports.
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
                last_completed_block INTEGER,
                status TEXT NOT NULL,
                updated_at_utc TEXT NOT NULL,
                PRIMARY KEY (chain_id, dataset_kind, range_start, range_end)
            );
            CREATE TABLE IF NOT EXISTS checkpoint_completed_blocks (
                chain_id INTEGER NOT NULL,
                dataset_kind TEXT NOT NULL,
                range_start INTEGER NOT NULL,
                range_end INTEGER NOT NULL,
                block_number INTEGER NOT NULL,
                PRIMARY KEY (chain_id, dataset_kind, range_start, range_end, block_number)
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
                range_source TEXT NOT NULL DEFAULT 'OBSERVED_SESSION_WINDOW',
                created_at_utc TEXT NOT NULL
            );",
        )?;
        let mut has_range_source = false;
        {
            let mut stmt = conn.prepare("PRAGMA table_info(completeness_reports)")?;
            let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for c in cols {
                if c? == "range_source" {
                    has_range_source = true;
                    break;
                }
            }
        }
        if !has_range_source {
            conn.execute(
                "ALTER TABLE completeness_reports ADD COLUMN range_source TEXT NOT NULL DEFAULT 'OBSERVED_SESSION_WINDOW'",
                [],
            )?;
        }
        Ok(Self { conn })
    }

    /// Returns the next block to fetch when resuming an acquisition range, or `None` if already `COMPLETE`.
    /// Propagates any SQLite read or status-parsing error; only `QueryReturnedNoRows` means a new range.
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

        let row: Option<(Option<i64>, String)> = self
            .conn
            .query_row(
                "SELECT last_completed_block, status
                 FROM acquisition_checkpoints
                 WHERE chain_id = ?1 AND dataset_kind = ?2 AND range_start = ?3 AND range_end = ?4",
                params![ch, dataset_kind, rs, re],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        match row {
            None => Ok(Some(range_start)),
            Some((_, raw_status)) => {
                let status = CheckpointStatus::parse(&raw_status)?;
                if status == CheckpointStatus::Complete {
                    return Ok(None);
                }
                match row_last_block_to_next(
                    row_opt_u64(row_last_block_i64(&self.conn, ch, dataset_kind, rs, re)?),
                    range_start,
                    range_end,
                ) {
                    Ok(v) => Ok(v),
                    Err(e) => Err(e),
                }
            }
        }
    }

    /// Loads the most recent live-stream checkpoint (`range_end = OPEN_ENDED_RANGE_END`) for
    /// `(chain_id, dataset_kind)`. Propagates SQLite read errors and corrupt `CheckpointStatus` values.
    pub fn latest_live_stream_checkpoint(
        &self,
        chain_id: u64,
        dataset_kind: &str,
    ) -> Result<Option<(u64, u64, Option<u64>)>> {
        let ch = to_i64(chain_id, "chain_id")?;
        let re = to_i64(OPEN_ENDED_RANGE_END, "range_end")?;
        let row: Option<(i64, Option<i64>, String)> = self
            .conn
            .query_row(
                "SELECT range_start, last_completed_block, status
                 FROM acquisition_checkpoints
                 WHERE chain_id = ?1 AND dataset_kind = ?2 AND range_end = ?3
                 ORDER BY range_start DESC
                 LIMIT 1",
                params![ch, dataset_kind, re],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        match row {
            None => Ok(None),
            Some((rs, last_opt, raw_status)) => {
                let _ = CheckpointStatus::parse(&raw_status)?;
                let range_start = u64::try_from(rs).map_err(|_| {
                    anyhow!("Corrupt negative range_start={rs} in acquisition_checkpoints")
                })?;
                let last_blk = last_opt
                    .map(|v| {
                        u64::try_from(v).map_err(|_| {
                            anyhow!("Corrupt negative last_completed_block={v} in acquisition_checkpoints")
                        })
                    })
                    .transpose()?;
                Ok(Some((range_start, OPEN_ENDED_RANGE_END, last_blk)))
            }
        }
    }

    /// Persists the initial live-stream baseline `(baseline_block, OPEN_ENDED_RANGE_END)` when no
    /// prior live checkpoint exists, or returns the existing `(range_start, last_completed_block)`.
    /// Never claims coverage before `baseline_block`.
    pub fn initialize_live_baseline(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        baseline_block: u64,
    ) -> Result<(u64, Option<u64>)> {
        if let Some((rs, _, last)) = self.latest_live_stream_checkpoint(chain_id, dataset_kind)? {
            return Ok((rs, last));
        }
        let ch = to_i64(chain_id, "chain_id")?;
        let rs = to_i64(baseline_block, "baseline_block")?;
        let re = to_i64(OPEN_ENDED_RANGE_END, "range_end")?;
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO acquisition_checkpoints (chain_id, dataset_kind, range_start, range_end, last_completed_block, status, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6)",
            params![ch, dataset_kind, rs, re, CheckpointStatus::InProgress.as_str(), now],
        )?;
        Ok((baseline_block, None))
    }

    /// Records a completed block in `checkpoint_completed_blocks` and advances `last_completed_block`
    /// **strictly contiguously** from `range_start` inside one SQLite transaction.
    /// Out-of-order completions never skip earlier uncompleted blocks.
    pub fn mark_block_completed(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
        block_number: u64,
    ) -> Result<Option<u64>> {
        if range_end < range_start || block_number < range_start || block_number > range_end {
            bail!("Block {block_number} outside range {range_start}..={range_end}");
        }
        let ch = to_i64(chain_id, "chain_id")?;
        let rs = to_i64(range_start, "range_start")?;
        let re = to_i64(range_end, "range_end")?;
        let blk = to_i64(block_number, "block_number")?;
        let now = Utc::now().to_rfc3339();

        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO checkpoint_completed_blocks (chain_id, dataset_kind, range_start, range_end, block_number)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![ch, dataset_kind, rs, re, blk],
        )?;

        let mut contiguous_last: Option<u64> = None;
        {
            let mut stmt = tx.prepare(
                "SELECT block_number FROM checkpoint_completed_blocks
                 WHERE chain_id = ?1 AND dataset_kind = ?2 AND range_start = ?3 AND range_end = ?4
                 ORDER BY block_number ASC",
            )?;
            let rows = stmt.query_map(params![ch, dataset_kind, rs, re], |r| r.get::<_, i64>(0))?;
            let mut expected = range_start;
            for r in rows {
                let b = r? as u64;
                if b == expected {
                    contiguous_last = Some(b);
                    expected = expected.saturating_add(1);
                } else if b > expected {
                    break;
                }
            }
        }

        let status = if contiguous_last == Some(range_end) {
            CheckpointStatus::Complete
        } else {
            CheckpointStatus::InProgress
        };
        let last_i64 = contiguous_last
            .map(|v| to_i64(v, "last_completed_block"))
            .transpose()?;
        tx.execute(
            "INSERT INTO acquisition_checkpoints (chain_id, dataset_kind, range_start, range_end, last_completed_block, status, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(chain_id, dataset_kind, range_start, range_end) DO UPDATE SET
                last_completed_block = excluded.last_completed_block,
                status = excluded.status,
                updated_at_utc = excluded.updated_at_utc",
            params![ch, dataset_kind, rs, re, last_i64, status.as_str(), now],
        )?;
        tx.commit()?;
        Ok(contiguous_last)
    }

    pub fn save_report(&self, r: &ChainCompletenessReport) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO completeness_reports (
                chain_id, dataset_kind, from_block, to_block, expected_blocks, observed_blocks,
                missing_blocks, delayed_blocks, unrecovered_blocks, archive_unavailable, state_pruned,
                rate_limited, transport_errors, provider_unsupported, unknown_errors,
                provenance, confidence, completeness_status, range_source, created_at_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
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
                r.range_source.as_str(),
                now,
            ],
        )?;
        Ok(())
    }

    pub fn report_count(&self) -> Result<u64> {
        let cnt: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM completeness_reports", [], |r| {
                    r.get(0)
                })?;
        Ok(cnt as u64)
    }

    #[doc(hidden)]
    pub fn drop_completed_blocks_table_for_test(&self) -> Result<()> {
        self.conn
            .execute_batch("DROP TABLE checkpoint_completed_blocks;")?;
        Ok(())
    }
}

fn row_last_block_i64(
    conn: &Connection,
    ch: i64,
    dataset_kind: &str,
    rs: i64,
    re: i64,
) -> Result<Option<i64>> {
    let val: Option<i64> = conn.query_row(
        "SELECT last_completed_block FROM acquisition_checkpoints
         WHERE chain_id = ?1 AND dataset_kind = ?2 AND range_start = ?3 AND range_end = ?4",
        params![ch, dataset_kind, rs, re],
        |r| r.get(0),
    )?;
    Ok(val)
}

fn row_opt_u64(v: Option<i64>) -> Option<u64> {
    v.map(|x| x as u64)
}

fn row_last_block_to_next(
    last: Option<u64>,
    range_start: u64,
    range_end: u64,
) -> Result<Option<u64>> {
    match last {
        None => Ok(Some(range_start)),
        Some(b) => {
            let next = b.saturating_add(1);
            if next > range_end {
                Ok(None)
            } else {
                Ok(Some(next))
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckpointWorkerStats {
    pub persisted_blocks: u64,
    pub queue_full_events: u64,
    pub write_errors: u64,
    pub last_contiguous_block: Option<u64>,
}

struct CheckpointCmd {
    chain_id: u64,
    dataset_kind: String,
    range_start: u64,
    range_end: u64,
    block_number: u64,
    ack: Option<Arc<AtomicU8>>,
}

/// Cloneable, lossless handle for enqueuing completed blocks to `CheckpointPersistenceWorker`
/// directly from acquisition paths without routing through lossy telemetry.
#[derive(Clone)]
pub struct CheckpointPersistenceHandle {
    tx: mpsc::SyncSender<CheckpointCmd>,
    persisted_blocks: Arc<AtomicU64>,
    queue_full_events: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
    worker_exited: Arc<AtomicBool>,
    last_contiguous: Arc<Mutex<Option<u64>>>,
}

impl CheckpointPersistenceHandle {
    /// Non-blocking bounded enqueue for async callers: returns `Ok(true)` if queued,
    /// `Ok(false)` if the bounded queue is currently full (incrementing `queue_full_events`),
    /// or `Err` if the worker is disconnected or recorded a prior SQLite write failure.
    pub fn try_enqueue_block_completed(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
        block_number: u64,
    ) -> Result<bool> {
        Ok(self
            .try_enqueue_block_completed_internal(
                chain_id,
                dataset_kind,
                range_start,
                range_end,
                block_number,
                None,
            )?
            .is_some())
    }

    /// Non-blocking bounded enqueue returning an `Arc<AtomicU8>` acknowledgement handle
    /// (`0` = pending, `1` = SQLite write succeeded, `2` = SQLite write failed) when queued,
    /// or `Ok(None)` when the bounded queue is currently full.
    pub fn try_enqueue_block_completed_with_ack(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
        block_number: u64,
    ) -> Result<Option<Arc<AtomicU8>>> {
        let ack = Arc::new(AtomicU8::new(0));
        self.try_enqueue_block_completed_internal(
            chain_id,
            dataset_kind,
            range_start,
            range_end,
            block_number,
            Some(ack),
        )
    }

    fn try_enqueue_block_completed_internal(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
        block_number: u64,
        ack: Option<Arc<AtomicU8>>,
    ) -> Result<Option<Arc<AtomicU8>>> {
        let prior_errs = self.write_errors.load(Ordering::Relaxed);
        if prior_errs > 0 {
            bail!(
                "Checkpoint persistence worker recorded {prior_errs} prior SQLite write failure(s)"
            );
        }
        if self.worker_exited.load(Ordering::Acquire) {
            bail!("CheckpointPersistenceWorker terminated unexpectedly");
        }
        let cmd = CheckpointCmd {
            chain_id,
            dataset_kind: dataset_kind.to_string(),
            range_start,
            range_end,
            block_number,
            ack: ack.clone(),
        };
        match self.tx.try_send(cmd) {
            Ok(()) => Ok(Some(ack.unwrap_or_else(|| Arc::new(AtomicU8::new(0))))),
            Err(mpsc::TrySendError::Full(_)) => {
                let qf = self.queue_full_events.fetch_add(1, Ordering::Relaxed) + 1;
                if qf == 1 || qf % 100 == 0 {
                    warn!(
                        block_number,
                        queue_full_events = qf,
                        "Checkpoint persistence queue saturated; caller should yield/backpressure"
                    );
                }
                Ok(None)
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.write_errors.fetch_add(1, Ordering::Relaxed);
                bail!("Checkpoint persistence worker channel disconnected");
            }
        }
    }

    /// Enqueues a completed block for durable checkpoint persistence.
    /// When the bounded queue is full, increments `queue_full_events` and applies blocking
    /// backpressure so updates are never silently lost. Fails fast if prior SQLite writes failed.
    pub fn enqueue_block_completed(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
        block_number: u64,
    ) -> Result<()> {
        let prior_errs = self.write_errors.load(Ordering::Relaxed);
        if prior_errs > 0 {
            bail!(
                "Checkpoint persistence worker recorded {prior_errs} prior SQLite write failure(s)"
            );
        }
        if self.worker_exited.load(Ordering::Acquire) {
            bail!("CheckpointPersistenceWorker terminated unexpectedly");
        }
        let cmd = CheckpointCmd {
            chain_id,
            dataset_kind: dataset_kind.to_string(),
            range_start,
            range_end,
            block_number,
            ack: None,
        };
        match self.tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(cmd)) => {
                let qf = self.queue_full_events.fetch_add(1, Ordering::Relaxed) + 1;
                warn!(
                    block_number = cmd.block_number,
                    queue_full_events = qf,
                    "Checkpoint persistence queue saturated; applying backpressure to avoid silent loss"
                );
                self.tx.send(cmd).map_err(|_| {
                    self.write_errors.fetch_add(1, Ordering::Relaxed);
                    anyhow!("Checkpoint persistence worker channel disconnected while draining backpressure")
                })
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.write_errors.fetch_add(1, Ordering::Relaxed);
                bail!("Checkpoint persistence worker channel disconnected");
            }
        }
    }

    pub fn is_worker_exited(&self) -> bool {
        self.worker_exited.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> CheckpointWorkerStats {
        CheckpointWorkerStats {
            persisted_blocks: self.persisted_blocks.load(Ordering::Relaxed),
            queue_full_events: self.queue_full_events.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            last_contiguous_block: self.last_contiguous.lock().ok().and_then(|g| *g),
        }
    }
}

/// Bounded background persistence worker for durable contiguous acquisition checkpoints.
/// Never silently drops updates on queue saturation; tracks queue-full and SQLite write errors
/// explicitly and drains all queued writes on `shutdown_and_drain`.
pub struct CheckpointPersistenceWorker {
    tx: Option<mpsc::SyncSender<CheckpointCmd>>,
    handle: Option<JoinHandle<Result<()>>>,
    persisted_blocks: Arc<AtomicU64>,
    queue_full_events: Arc<AtomicU64>,
    write_errors: Arc<AtomicU64>,
    worker_exited: Arc<AtomicBool>,
    last_contiguous: Arc<Mutex<Option<u64>>>,
    last_error: Arc<Mutex<Option<String>>>,
}

struct WorkerExitGuard(Arc<AtomicBool>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl CheckpointPersistenceWorker {
    pub fn spawn(db_path: &str, queue_capacity: usize) -> Result<Self> {
        Self::spawn_internal(db_path, queue_capacity, None)
    }

    #[cfg(test)]
    fn spawn_with_panic_on_block_for_test(
        db_path: &str,
        queue_capacity: usize,
        panic_on_block: u64,
    ) -> Result<Self> {
        Self::spawn_internal(db_path, queue_capacity, Some(panic_on_block))
    }

    fn spawn_internal(
        db_path: &str,
        queue_capacity: usize,
        panic_on_block: Option<u64>,
    ) -> Result<Self> {
        let cap = queue_capacity.max(1);
        // Fail fast if the SQLite checkpoint store cannot be opened/initialized at startup.
        let store = DataCompletenessStore::new(db_path)?;
        let (tx, rx) = mpsc::sync_channel::<CheckpointCmd>(cap);
        let persisted_blocks = Arc::new(AtomicU64::new(0));
        let queue_full_events = Arc::new(AtomicU64::new(0));
        let write_errors = Arc::new(AtomicU64::new(0));
        let worker_exited = Arc::new(AtomicBool::new(false));
        let last_contiguous = Arc::new(Mutex::new(None));
        let last_error = Arc::new(Mutex::new(None));

        let p_cnt = Arc::clone(&persisted_blocks);
        let w_err = Arc::clone(&write_errors);
        let w_exit = Arc::clone(&worker_exited);
        let l_cont = Arc::clone(&last_contiguous);
        let l_err = Arc::clone(&last_error);

        let handle = std::thread::Builder::new()
            .name("cryp-checkpoint-writer".to_string())
            .spawn(move || -> Result<()> {
                let _exit_guard = WorkerExitGuard(w_exit);
                while let Ok(cmd) = rx.recv() {
                    if panic_on_block == Some(cmd.block_number) {
                        panic!(
                            "Simulated CheckpointPersistenceWorker panic after dequeuing block {}",
                            cmd.block_number
                        );
                    }
                    match store.mark_block_completed(
                        cmd.chain_id,
                        &cmd.dataset_kind,
                        cmd.range_start,
                        cmd.range_end,
                        cmd.block_number,
                    ) {
                        Ok(cont) => {
                            p_cnt.fetch_add(1, Ordering::Relaxed);
                            if let Ok(mut guard) = l_cont.lock() {
                                *guard = cont;
                            }
                            if let Some(ack) = cmd.ack {
                                ack.store(1, Ordering::Release);
                            }
                        }
                        Err(e) => {
                            let errs = w_err.fetch_add(1, Ordering::Relaxed) + 1;
                            let msg = format!("{e:#}");
                            error!(
                                chain_id = cmd.chain_id,
                                block_number = cmd.block_number,
                                write_errors = errs,
                                error = %msg,
                                "CheckpointPersistenceWorker SQLite write failed"
                            );
                            if let Ok(mut guard) = l_err.lock() {
                                *guard = Some(msg);
                            }
                            if let Some(ack) = cmd.ack {
                                ack.store(2, Ordering::Release);
                            }
                        }
                    }
                }
                Ok(())
            })
            .context("Failed to spawn CheckpointPersistenceWorker thread")?;

        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
            persisted_blocks,
            queue_full_events,
            write_errors,
            worker_exited,
            last_contiguous,
            last_error,
        })
    }

    /// Returns a cloneable handle for acquisition producers. Note: all `CheckpointPersistenceHandle`
    /// clones must be dropped before `shutdown_and_drain()` can finish draining.
    pub fn handle(&self) -> Result<CheckpointPersistenceHandle> {
        let Some(tx) = &self.tx else {
            bail!("CheckpointPersistenceWorker already shut down");
        };
        Ok(CheckpointPersistenceHandle {
            tx: tx.clone(),
            persisted_blocks: Arc::clone(&self.persisted_blocks),
            queue_full_events: Arc::clone(&self.queue_full_events),
            write_errors: Arc::clone(&self.write_errors),
            worker_exited: Arc::clone(&self.worker_exited),
            last_contiguous: Arc::clone(&self.last_contiguous),
        })
    }

    /// Enqueues a completed block for durable checkpoint persistence.
    /// When the bounded queue is full, increments `queue_full_events` and applies blocking
    /// backpressure so updates are never silently lost.
    pub fn enqueue_block_completed(
        &self,
        chain_id: u64,
        dataset_kind: &str,
        range_start: u64,
        range_end: u64,
        block_number: u64,
    ) -> Result<()> {
        let Some(tx) = &self.tx else {
            bail!("CheckpointPersistenceWorker already shut down");
        };
        let cmd = CheckpointCmd {
            chain_id,
            dataset_kind: dataset_kind.to_string(),
            range_start,
            range_end,
            block_number,
            ack: None,
        };
        match tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(cmd)) => {
                let qf = self.queue_full_events.fetch_add(1, Ordering::Relaxed) + 1;
                warn!(
                    block_number = cmd.block_number,
                    queue_full_events = qf,
                    "Checkpoint persistence queue saturated; applying backpressure to avoid silent loss"
                );
                tx.send(cmd).map_err(|_| {
                    self.write_errors.fetch_add(1, Ordering::Relaxed);
                    anyhow!("Checkpoint persistence worker channel disconnected while draining backpressure")
                })
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.write_errors.fetch_add(1, Ordering::Relaxed);
                bail!("Checkpoint persistence worker channel disconnected");
            }
        }
    }

    pub fn is_worker_exited(&self) -> bool {
        self.worker_exited.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> CheckpointWorkerStats {
        CheckpointWorkerStats {
            persisted_blocks: self.persisted_blocks.load(Ordering::Relaxed),
            queue_full_events: self.queue_full_events.load(Ordering::Relaxed),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            last_contiguous_block: self.last_contiguous.lock().ok().and_then(|g| *g),
        }
    }

    /// Closes the queue, drains all pending checkpoint writes, and propagates any write errors.
    pub fn shutdown_and_drain(mut self) -> Result<CheckpointWorkerStats> {
        drop(self.tx.take());
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(res) => res?,
                Err(_) => bail!("CheckpointPersistenceWorker thread panicked"),
            }
        }
        let st = self.stats();
        if st.write_errors > 0 {
            let detail = self
                .last_error
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "unknown SQLite write error".to_string());
            bail!(
                "CheckpointPersistenceWorker encountered {} write error(s) during acquisition (last: {})",
                st.write_errors,
                detail
            );
        }
        Ok(st)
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
    fn test_coverage_confidence_delayed_gate_and_overflow_bounds() {
        // Full u64 range must fail with overflow error rather than panicking/wrapping
        let empty = BTreeSet::new();
        assert!(BlockCoverageMetrics::from_observed_sets(
            8453,
            0,
            u64::MAX,
            &empty,
            &empty,
            &empty
        )
        .is_err());

        // Leading & trailing missing blocks in requested range 100..=109 when only 102..=107 observed
        let partial_obs: BTreeSet<u64> = (102..=107).collect();
        let cov_lead_trail =
            BlockCoverageMetrics::from_observed_sets(8453, 100, 109, &partial_obs, &empty, &empty)
                .unwrap();
        assert_eq!(cov_lead_trail.expected_blocks, 10);
        assert_eq!(cov_lead_trail.observed_blocks, 6);
        assert_eq!(cov_lead_trail.missing_blocks, 4);

        // Delayed blocks > 0 MUST prevent COMPLETE even if observed == expected
        let observed: BTreeSet<u64> = (100..=109).collect();
        let delayed: BTreeSet<u64> = BTreeSet::from([104]);
        let cov_delayed =
            BlockCoverageMetrics::from_observed_sets(8453, 100, 109, &observed, &delayed, &empty)
                .unwrap();
        let r_delayed = ChainCompletenessReport::evaluate(
            "base_swaps",
            cov_delayed,
            FailureBreakdown::default(),
            DataProvenance::HistoricallyObserved,
        );
        assert_eq!(r_delayed.completeness_status, CompletenessStatus::Partial);
        assert_eq!(r_delayed.confidence, DataConfidence::Medium);

        // Clean 100% timely coverage -> COMPLETE + HIGH
        let cov_full =
            BlockCoverageMetrics::from_observed_sets(8453, 100, 109, &observed, &empty, &empty)
                .unwrap();
        let r_complete = ChainCompletenessReport::evaluate(
            "base_swaps",
            cov_full.clone(),
            FailureBreakdown::default(),
            DataProvenance::HistoricallyObserved,
        );
        assert_eq!(r_complete.completeness_status, CompletenessStatus::Complete);
        assert_eq!(r_complete.confidence, DataConfidence::High);

        // Archive failure -> PARTIAL + LOW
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
    }

    #[test]
    fn test_out_of_order_checkpoints_and_db_error_propagation() {
        let dir = std::env::temp_dir();
        let db = dir.join("cryp_qa_completeness_ooo_err_test.db");
        let _ = std::fs::remove_file(&db);

        {
            let store = DataCompletenessStore::new(db.to_str().unwrap()).unwrap();
            assert_eq!(
                store.next_resume_block(8453, "swaps", 100, 105).unwrap(),
                Some(100)
            );

            // Out-of-order block 104 completes before 100..=103:
            // next_resume_block MUST remain 100 (cannot skip 100..=103!)
            assert_eq!(
                store
                    .mark_block_completed(8453, "swaps", 100, 105, 104)
                    .unwrap(),
                None
            );
            assert_eq!(
                store.next_resume_block(8453, "swaps", 100, 105).unwrap(),
                Some(100)
            );

            // Complete 100..=103 -> contiguous progress advances through 104, resume becomes 105!
            store
                .mark_block_completed(8453, "swaps", 100, 105, 100)
                .unwrap();
            store
                .mark_block_completed(8453, "swaps", 100, 105, 101)
                .unwrap();
            store
                .mark_block_completed(8453, "swaps", 100, 105, 102)
                .unwrap();
            let cont = store
                .mark_block_completed(8453, "swaps", 100, 105, 103)
                .unwrap();
            assert_eq!(cont, Some(104));
            assert_eq!(
                store.next_resume_block(8453, "swaps", 100, 105).unwrap(),
                Some(105)
            );

            // Complete 105 -> COMPLETE -> resume returns None
            let done = store
                .mark_block_completed(8453, "swaps", 100, 105, 105)
                .unwrap();
            assert_eq!(done, Some(105));
            assert_eq!(
                store.next_resume_block(8453, "swaps", 100, 105).unwrap(),
                None
            );

            // Corrupt status or dropped table MUST propagate Err (not silently return Some(100))
            store
                .conn
                .execute(
                    "UPDATE acquisition_checkpoints SET status = 'CORRUPT_STATUS' WHERE chain_id = 8453",
                    [],
                )
                .unwrap();
            assert!(store.next_resume_block(8453, "swaps", 100, 105).is_err());

            store
                .conn
                .execute_batch("DROP TABLE acquisition_checkpoints;")
                .unwrap();
            assert!(store.next_resume_block(8453, "swaps", 100, 105).is_err());
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_checkpoint_worker_queue_saturation_write_failure_and_clean_drain() {
        let mut p = std::env::temp_dir();
        p.push(format!("cryp_cp_worker_{}.db", std::process::id()));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        // 1. Bounded queue saturation (capacity=2) + clean drain: no updates silently lost
        {
            let worker = CheckpointPersistenceWorker::spawn(&db, 2).unwrap();
            for blk in 200..=219 {
                worker
                    .enqueue_block_completed(8453, "live_stream", 200, 219, blk)
                    .unwrap();
            }
            let stats = worker.shutdown_and_drain().unwrap();
            assert_eq!(stats.persisted_blocks, 20);
            assert_eq!(stats.write_errors, 0);
            assert_eq!(stats.last_contiguous_block, Some(219));

            let store = DataCompletenessStore::new(&db).unwrap();
            assert_eq!(
                store
                    .next_resume_block(8453, "live_stream", 200, 219)
                    .unwrap(),
                None
            );
        }

        // 2. Crash before uncommitted/unpersisted blocks -> resume stops at last durable block
        {
            let worker = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
            worker
                .enqueue_block_completed(8453, "crash_sim", 300, 305, 300)
                .unwrap();
            worker
                .enqueue_block_completed(8453, "crash_sim", 300, 305, 301)
                .unwrap();
            let stats = worker.shutdown_and_drain().unwrap();
            assert_eq!(stats.last_contiguous_block, Some(301));
            // 302..=305 were never committed before simulated crash
            let store = DataCompletenessStore::new(&db).unwrap();
            assert_eq!(
                store
                    .next_resume_block(8453, "crash_sim", 300, 305)
                    .unwrap(),
                Some(302)
            );
        }

        // 3. Database write failure -> shutdown_and_drain propagates Err with write_errors > 0
        {
            let worker = CheckpointPersistenceWorker::spawn(&db, 4).unwrap();
            {
                let conn = Connection::open(&db).unwrap();
                conn.execute_batch("DROP TABLE checkpoint_completed_blocks;")
                    .unwrap();
            }
            worker
                .enqueue_block_completed(8453, "err_sim", 400, 405, 400)
                .unwrap();
            let err = worker.shutdown_and_drain().unwrap_err();
            assert!(err.to_string().contains("write error"));
        }

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn test_real_checkpoint_worker_panic_after_dequeue_unblocks_ack_and_preserves_cursor() {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cryp_real_cp_panic_shared_{}.db",
            std::process::id()
        ));
        let db = p.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db);

        let store = DataCompletenessStore::new(&db).unwrap();
        store
            .initialize_live_baseline(8453, "real_cp_panic", 100)
            .unwrap();
        drop(store);

        let cp =
            CheckpointPersistenceWorker::spawn_with_panic_on_block_for_test(&db, 4, 101).unwrap();
        let cp_handle = cp.handle().unwrap();

        // Block 100 commits cleanly and ack transitions to 1
        let ack_100 = cp_handle
            .try_enqueue_block_completed_with_ack(
                8453,
                "real_cp_panic",
                100,
                OPEN_ENDED_RANGE_END,
                100,
            )
            .unwrap()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while ack_100.load(Ordering::Acquire) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "block 100 ack timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(ack_100.load(Ordering::Acquire), 1);

        // Block 101 is dequeued and panics the real worker thread before SQLite write or ack!
        // Start a concurrent waiter that observes ack_101 == 0 and blocks until worker_exited unblocks it.
        let ack_101 = cp_handle
            .try_enqueue_block_completed_with_ack(
                8453,
                "real_cp_panic",
                100,
                OPEN_ENDED_RANGE_END,
                101,
            )
            .unwrap()
            .unwrap();
        let waiter_handle_cp = cp_handle.clone();
        let ack_for_waiter = Arc::clone(&ack_101);
        let waiter = std::thread::spawn(move || -> Result<()> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                match ack_for_waiter.load(Ordering::Acquire) {
                    1 => return Ok(()),
                    2 => bail!("Checkpoint SQLite write failed for block 101"),
                    _ => {
                        if waiter_handle_cp.is_worker_exited() {
                            match ack_for_waiter.load(Ordering::Acquire) {
                                1 => return Ok(()),
                                2 => bail!("Checkpoint SQLite write failed for block 101"),
                                _ => bail!("CheckpointPersistenceWorker terminated unexpectedly before acknowledging block 101"),
                            }
                        }
                        if std::time::Instant::now() >= deadline {
                            bail!("Timed out waiting for worker exit");
                        }
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
            }
        });

        let waiter_err = waiter.join().unwrap().unwrap_err();
        assert!(waiter_err.to_string().contains("terminated unexpectedly"));
        assert!(cp_handle.is_worker_exited());
        assert_eq!(ack_101.load(Ordering::Acquire), 0);
        assert!(cp_handle
            .try_enqueue_block_completed_with_ack(
                8453,
                "real_cp_panic",
                100,
                OPEN_ENDED_RANGE_END,
                102,
            )
            .is_err());

        drop(cp_handle);
        let drain_err = cp.shutdown_and_drain().unwrap_err();
        assert!(drain_err.to_string().contains("panicked"));

        // Block 101 must NOT be durably checkpointed
        let store = DataCompletenessStore::new(&db).unwrap();
        assert_eq!(
            store
                .latest_live_stream_checkpoint(8453, "real_cp_panic")
                .unwrap(),
            Some((100, OPEN_ENDED_RANGE_END, Some(100)))
        );

        let _ = std::fs::remove_file(&db);
    }
}
