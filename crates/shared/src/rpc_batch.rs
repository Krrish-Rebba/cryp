use crate::opportunity_verifier::{verify_leg_pool_deployment_at_block, VerifiedSwapLeg};
use crate::pool_state::PoolProtocol;
use alloy::eips::BlockId;
use alloy::primitives::Address;
use alloy::providers::Provider;
use alloy::transports::Transport;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

/// Immutable deployment identity key. Never stores historical pool state (reserves/ticks/liquidity).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeploymentIdentityKey {
    pub chain_id: u64,
    pub factory: Address,
    pub router_or_quoter: Address,
    pub pool: Address,
    pub token0: Address,
    pub token1: Address,
    pub protocol: PoolProtocol,
    pub fee_or_tick_spacing: i32,
    pub stable: bool,
}

impl DeploymentIdentityKey {
    pub fn from_leg(
        chain_id: u64,
        leg: &VerifiedSwapLeg,
        token_a: Address,
        token_b: Address,
    ) -> Result<Self> {
        if token_a.is_zero() || token_b.is_zero() || token_a == token_b {
            bail!("Invalid token pair ({token_a:?}, {token_b:?}) for deployment identity key");
        }
        let (token0, token1) = if token_a < token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };
        Ok(Self {
            chain_id,
            factory: leg.factory,
            router_or_quoter: leg.router_or_quoter,
            pool: leg.pool,
            token0,
            token1,
            protocol: leg.protocol,
            fee_or_tick_spacing: leg.fee_or_tick_spacing,
            stable: leg.stable,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
}

/// Thread-safe cache of verified immutable pool deployment identities.
#[derive(Debug, Clone, Default)]
pub struct DeploymentIdentityCache {
    inner: Arc<Mutex<DeploymentIdentityCacheInner>>,
}

#[derive(Debug, Default)]
struct DeploymentIdentityCacheInner {
    verified: HashSet<DeploymentIdentityKey>,
    hits: u64,
    misses: u64,
}

impl DeploymentIdentityCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, key: &DeploymentIdentityKey) -> bool {
        let mut guard = self.inner.lock().expect("deployment cache mutex poisoned");
        if guard.verified.contains(key) {
            guard.hits += 1;
            true
        } else {
            guard.misses += 1;
            false
        }
    }

    pub fn insert_verified(&self, key: DeploymentIdentityKey) {
        let mut guard = self.inner.lock().expect("deployment cache mutex poisoned");
        guard.verified.insert(key);
    }

    pub fn stats(&self) -> DeploymentCacheStats {
        let guard = self.inner.lock().expect("deployment cache mutex poisoned");
        DeploymentCacheStats {
            hits: guard.hits,
            misses: guard.misses,
            entries: guard.verified.len(),
        }
    }
}

/// Verifies pool-to-quote deployment identity using the cache, failing closed on any mismatch
/// or RPC failure without caching failed results.
pub async fn verify_leg_pool_deployment_cached<P, T>(
    provider: &P,
    cache: &DeploymentIdentityCache,
    chain_id: u64,
    leg: &VerifiedSwapLeg,
    token_in: Address,
    token_out: Address,
    block_id: BlockId,
) -> Result<()>
where
    P: Provider<T>,
    T: Transport + Clone,
{
    let key = DeploymentIdentityKey::from_leg(chain_id, leg, token_in, token_out)?;
    if cache.contains(&key) {
        return Ok(());
    }
    verify_leg_pool_deployment_at_block(provider, leg, token_in, token_out, block_id).await?;
    cache.insert_verified(key);
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcRawError {
    pub code: i64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonRpcRawResponse {
    pub id: Option<u64>,
    pub result: Option<Value>,
    pub error: Option<JsonRpcRawError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchItemOutcome {
    Ok(Value),
    RpcError(JsonRpcRawError),
    MissingResponse,
    DuplicateResponseId,
    MalformedResponse,
}

/// Correlates raw JSON-RPC batch responses to the expected ordered request IDs.
/// Handles reordered, missing, duplicate, and partial-error responses deterministically.
pub fn correlate_batch_responses(
    expected_ids: &[u64],
    responses: Vec<JsonRpcRawResponse>,
) -> Vec<(u64, BatchItemOutcome)> {
    let mut by_id: HashMap<u64, BatchItemOutcome> = HashMap::with_capacity(responses.len());
    for resp in responses {
        let Some(id) = resp.id else {
            continue;
        };
        if by_id.contains_key(&id) {
            by_id.insert(id, BatchItemOutcome::DuplicateResponseId);
            continue;
        }
        let outcome = match (resp.result, resp.error) {
            (Some(val), None) => BatchItemOutcome::Ok(val),
            (None, Some(err)) => BatchItemOutcome::RpcError(err),
            _ => BatchItemOutcome::MalformedResponse,
        };
        by_id.insert(id, outcome);
    }

    expected_ids
        .iter()
        .map(|&id| {
            let outcome = by_id
                .remove(&id)
                .unwrap_or(BatchItemOutcome::MissingResponse);
            (id, outcome)
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchRpcConfig {
    pub batch_size: usize,
    pub max_concurrency: usize,
    pub min_pacing_ms: u64,
    pub max_pacing_ms: u64,
}

impl Default for BatchRpcConfig {
    fn default() -> Self {
        Self {
            batch_size: 20,
            max_concurrency: 4,
            min_pacing_ms: 25,
            max_pacing_ms: 2_000,
        }
    }
}

/// Bounded concurrency + adaptive pacing controller for batched RPC execution.
#[derive(Debug)]
pub struct AdaptiveBatchScheduler {
    semaphore: Arc<Semaphore>,
    pacing_ms: Mutex<u64>,
    min_pacing_ms: u64,
    max_pacing_ms: u64,
}

impl AdaptiveBatchScheduler {
    pub fn new(config: &BatchRpcConfig) -> Result<Self> {
        if config.max_concurrency == 0 || config.max_concurrency > 16 {
            bail!(
                "max_concurrency must be in 1..=16, got {}",
                config.max_concurrency
            );
        }
        if config.batch_size == 0 {
            bail!("batch_size must be positive");
        }
        Ok(Self {
            semaphore: Arc::new(Semaphore::new(config.max_concurrency)),
            pacing_ms: Mutex::new(config.min_pacing_ms),
            min_pacing_ms: config.min_pacing_ms,
            max_pacing_ms: config.max_pacing_ms.max(config.min_pacing_ms),
        })
    }

    pub async fn acquire(&self) -> Result<tokio::sync::OwnedSemaphorePermit> {
        let permit = self.semaphore.clone().acquire_owned().await?;
        let delay = *self.pacing_ms.lock().expect("pacing mutex poisoned");
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        Ok(permit)
    }

    pub fn record_clean_batch(&self) {
        let mut guard = self.pacing_ms.lock().expect("pacing mutex poisoned");
        if *guard > self.min_pacing_ms {
            *guard = (*guard * 3 / 4).max(self.min_pacing_ms);
        }
    }

    pub fn record_throttled_or_error(&self) {
        let mut guard = self.pacing_ms.lock().expect("pacing mutex poisoned");
        let doubled = (*guard).max(25).saturating_mul(2);
        *guard = doubled.min(self.max_pacing_ms);
    }

    pub fn current_pacing_ms(&self) -> u64 {
        *self.pacing_ms.lock().expect("pacing mutex poisoned")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchBenchmarkStats {
    pub batch_size: usize,
    pub total_requests: usize,
    pub total_batches: usize,
    pub succeeded_requests: usize,
    pub partial_failed_requests: usize,
    pub rate_limited_errors: usize,
    pub timeout_errors: usize,
    pub other_errors: usize,
    pub response_bytes_total: u64,
    pub latencies_ms: Vec<u64>,
}

impl BatchBenchmarkStats {
    /// Nearest-rank ceiling percentile over observed batch latencies.
    pub fn percentile_ms(&self, pct: usize) -> u64 {
        if self.latencies_ms.is_empty() || pct == 0 {
            return self.latencies_ms.iter().copied().min().unwrap_or(0);
        }
        let mut sorted = self.latencies_ms.clone();
        sorted.sort_unstable();
        let rank = (sorted.len() * pct).div_ceil(100);
        let idx = rank.saturating_sub(1).min(sorted.len() - 1);
        sorted[idx]
    }

    /// Returns `Some(percentile)` only when `latencies_ms.len() >= min_samples`.
    pub fn checked_percentile_ms(&self, pct: usize, min_samples: usize) -> Option<u64> {
        if self.latencies_ms.len() < min_samples {
            None
        } else {
            Some(self.percentile_ms(pct))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    fn sample_leg(pool: Address) -> VerifiedSwapLeg {
        VerifiedSwapLeg {
            pool,
            protocol: PoolProtocol::UniswapV3,
            router_or_quoter: address!("3d4e44Eb1374240CE5F1B871ab261CD16335B76a"),
            factory: address!("33128a8fC17869897dcE68Ed026d694621f6FDfD"),
            fee_or_tick_spacing: 500,
            stable: false,
        }
    }

    #[test]
    fn test_deployment_identity_cache_key_and_no_poisoning() {
        let cache = DeploymentIdentityCache::new();
        let weth = address!("4200000000000000000000000000000000000006");
        let usdc = address!("833589fCD6eDb6E08f4c7C32D4f71b54bdA02913");
        let pool_a = address!("d0b53D9277642d899DF5C87A3966A349A798F224");
        let pool_b = address!("0000000000000000000000000000000000000001");

        let leg_a = sample_leg(pool_a);
        let key_forward = DeploymentIdentityKey::from_leg(8453, &leg_a, weth, usdc).unwrap();
        let key_reverse = DeploymentIdentityKey::from_leg(8453, &leg_a, usdc, weth).unwrap();
        assert_eq!(key_forward, key_reverse);

        // Initial miss
        assert!(!cache.contains(&key_forward));
        cache.insert_verified(key_forward.clone());
        // Subsequent hit regardless of swap direction
        assert!(cache.contains(&key_reverse));

        // Different pool or chain_id misses
        let leg_b = sample_leg(pool_b);
        let key_b = DeploymentIdentityKey::from_leg(8453, &leg_b, weth, usdc).unwrap();
        assert!(!cache.contains(&key_b));
        let key_other_chain = DeploymentIdentityKey::from_leg(42161, &leg_a, weth, usdc).unwrap();
        assert!(!cache.contains(&key_other_chain));

        let stats = cache.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.entries, 1);
    }

    #[test]
    fn test_correlate_batch_responses_handles_reordered_missing_duplicate_and_errors() {
        let expected = vec![10, 11, 12, 13, 14];
        let responses = vec![
            // Reordered id 12
            JsonRpcRawResponse {
                id: Some(12),
                result: Some(serde_json::json!("0xabc")),
                error: None,
            },
            // Error for id 10
            JsonRpcRawResponse {
                id: Some(10),
                result: None,
                error: Some(JsonRpcRawError {
                    code: -32000,
                    message: "rate limited".to_string(),
                }),
            },
            // Duplicate id 13
            JsonRpcRawResponse {
                id: Some(13),
                result: Some(serde_json::json!("0x1")),
                error: None,
            },
            JsonRpcRawResponse {
                id: Some(13),
                result: Some(serde_json::json!("0x2")),
                error: None,
            },
            // Malformed id 14 (neither result nor error)
            JsonRpcRawResponse {
                id: Some(14),
                result: None,
                error: None,
            },
            // id 11 intentionally missing
        ];

        let correlated = correlate_batch_responses(&expected, responses);
        assert_eq!(correlated.len(), 5);
        assert!(matches!(
            correlated[0],
            (10, BatchItemOutcome::RpcError(ref e)) if e.code == -32000
        ));
        assert_eq!(correlated[1], (11, BatchItemOutcome::MissingResponse));
        assert_eq!(
            correlated[2],
            (12, BatchItemOutcome::Ok(serde_json::json!("0xabc")))
        );
        assert_eq!(correlated[3], (13, BatchItemOutcome::DuplicateResponseId));
        assert_eq!(correlated[4], (14, BatchItemOutcome::MalformedResponse));
    }

    #[test]
    fn test_adaptive_scheduler_backoff_and_recovery() {
        let cfg = BatchRpcConfig {
            batch_size: 20,
            max_concurrency: 4,
            min_pacing_ms: 25,
            max_pacing_ms: 200,
        };
        let sched = AdaptiveBatchScheduler::new(&cfg).unwrap();
        assert_eq!(sched.current_pacing_ms(), 25);
        sched.record_throttled_or_error();
        assert_eq!(sched.current_pacing_ms(), 50);
        sched.record_throttled_or_error();
        assert_eq!(sched.current_pacing_ms(), 100);
        sched.record_throttled_or_error();
        assert_eq!(sched.current_pacing_ms(), 200);
        sched.record_throttled_or_error();
        assert_eq!(sched.current_pacing_ms(), 200);
        sched.record_clean_batch();
        assert_eq!(sched.current_pacing_ms(), 150);
    }

    #[test]
    fn test_batch_percentile_nearest_rank_and_sample_gating() {
        let small = BatchBenchmarkStats {
            latencies_ms: vec![657, 696, 710, 717, 760, 1123],
            ..Default::default()
        };
        assert_eq!(small.percentile_ms(50), 710);
        assert_eq!(small.percentile_ms(95), 1123);
        assert_eq!(small.percentile_ms(99), 1123);
        assert_eq!(small.checked_percentile_ms(95, 20), None);
        assert_eq!(small.checked_percentile_ms(99, 20), None);

        let sufficient = BatchBenchmarkStats {
            latencies_ms: (1..=20).map(|x| x * 10).collect(),
            ..Default::default()
        };
        assert_eq!(sufficient.checked_percentile_ms(50, 20), Some(100));
        assert_eq!(sufficient.checked_percentile_ms(95, 20), Some(190));
        assert_eq!(sufficient.checked_percentile_ms(99, 20), Some(200));
    }
}
