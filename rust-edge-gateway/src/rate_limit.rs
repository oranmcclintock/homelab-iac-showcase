use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

const MICROS_PER_SEC: u128 = 1_000_000;

/// Default maximum number of distinct source keys tracked by `KeyedRateLimiter`.
pub const DEFAULT_MAX_KEYS: usize = 1024;

#[derive(Debug)]
struct BucketState {
    /// Available tokens scaled by MICROS_PER_SEC for exact integer math.
    tokens_micros: u128,
    last_refill: Instant,
}

/// Deterministic token-bucket rate limiter using scaled integer arithmetic.
///
/// The internal mutex is held only for a few integer operations and never
/// across an `.await` point.
#[derive(Debug)]
pub struct TokenBucket {
    #[allow(dead_code)]
    capacity: u64,
    capacity_micros: u128,
    refill_per_sec: u64,
    state: Mutex<BucketState>,
}

impl TokenBucket {
    /// Creates a new token bucket starting full at `capacity` tokens.
    pub fn new(capacity: u64, refill_per_sec: u64) -> Self {
        let capacity_micros = u128::from(capacity).saturating_mul(MICROS_PER_SEC);
        Self {
            capacity,
            capacity_micros,
            refill_per_sec,
            state: Mutex::new(BucketState {
                tokens_micros: capacity_micros,
                last_refill: Instant::now(),
            }),
        }
    }

    /// Returns the configured maximum token capacity.
    #[cfg(test)]
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Attempts to consume one token at the current monotonic instant.
    #[allow(dead_code)]
    pub fn try_acquire(&self) -> bool {
        self.try_acquire_at(Instant::now())
    }

    /// Attempts to consume one token at an explicit monotonic instant.
    pub fn try_acquire_at(&self, now: Instant) -> bool {
        self.try_acquire_with_retry_after(now).is_ok()
    }

    /// Attempts to consume one token at an explicit monotonic instant.
    /// Returns `Ok(())` if allowed, or `Err(retry_after_secs)` (at least 1s) if rate-limited.
    pub fn try_acquire_with_retry_after(&self, now: Instant) -> Result<(), u64> {
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        let elapsed_micros = now.saturating_duration_since(state.last_refill).as_micros();
        if elapsed_micros > 0 {
            self.refill_locked(&mut state, elapsed_micros);
            state.last_refill = now;
        }

        if state.tokens_micros >= MICROS_PER_SEC {
            state.tokens_micros -= MICROS_PER_SEC;
            Ok(())
        } else {
            let retry_after = if self.refill_per_sec == 0 {
                1
            } else {
                let deficit_micros = MICROS_PER_SEC - state.tokens_micros;
                let wait_micros = deficit_micros.div_ceil(u128::from(self.refill_per_sec));
                wait_micros.div_ceil(MICROS_PER_SEC).max(1) as u64
            };
            Err(retry_after)
        }
    }

    /// Advances the bucket by an arbitrary number of microseconds without
    /// consuming a token, returning the resulting whole-token count.
    #[cfg(test)]
    pub fn refill_elapsed_micros(&self, elapsed_micros: u128) -> u64 {
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        self.refill_locked(&mut state, elapsed_micros);
        (state.tokens_micros / MICROS_PER_SEC) as u64
    }

    /// Returns the current whole-token count without mutating state.
    #[cfg(test)]
    pub fn available_tokens(&self) -> u64 {
        let state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        (state.tokens_micros / MICROS_PER_SEC) as u64
    }

    fn refill_locked(&self, state: &mut BucketState, elapsed_micros: u128) {
        let added_micros = elapsed_micros.saturating_mul(u128::from(self.refill_per_sec));
        state.tokens_micros = state
            .tokens_micros
            .saturating_add(added_micros)
            .min(self.capacity_micros);
    }
}

#[derive(Debug)]
struct KeyedEntry {
    bucket: TokenBucket,
    last_seen: Instant,
}

/// Per-source keyed token-bucket rate limiter with a bounded key map.
///
/// When a new source arrives and the map is at `max_keys`, the oldest/stalest
/// entry (earliest `last_seen`) is evicted before inserting the new bucket.
#[derive(Debug)]
pub struct KeyedRateLimiter {
    capacity: u64,
    refill_per_sec: u64,
    max_keys: usize,
    entries: Mutex<HashMap<String, KeyedEntry>>,
}

impl KeyedRateLimiter {
    pub fn new(capacity: u64, refill_per_sec: u64, max_keys: usize) -> Self {
        let max_keys = max_keys.max(1);
        Self {
            capacity,
            refill_per_sec,
            max_keys,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Attempts to consume one token for `source` at the current monotonic instant.
    pub fn try_acquire(&self, source: &str) -> Result<(), u64> {
        self.try_acquire_at(source, Instant::now())
    }

    /// Attempts to consume one token for `source` at an explicit monotonic instant.
    pub fn try_acquire_at(&self, source: &str, now: Instant) -> Result<(), u64> {
        let key = if source.is_empty() { "default" } else { source };
        let mut entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        if let Some(entry) = entries.get_mut(key) {
            entry.last_seen = now;
            return entry.bucket.try_acquire_with_retry_after(now);
        }

        if entries.len() >= self.max_keys {
            if let Some(oldest_key) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest_key);
            }
        }

        let bucket = TokenBucket::new(self.capacity, self.refill_per_sec);
        let result = bucket.try_acquire_with_retry_after(now);
        entries.insert(
            key.to_owned(),
            KeyedEntry {
                bucket,
                last_seen: now,
            },
        );
        result
    }

    #[cfg(test)]
    pub fn tracked_keys(&self) -> usize {
        let entries = match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::Duration;

    proptest! {
        #[test]
        fn tokens_never_exceed_capacity_after_arbitrary_refill(
            capacity in 0u64..10_000,
            refill_per_sec in 0u64..100_000,
            elapsed_micros in any::<u128>(),
        ) {
            let bucket = TokenBucket::new(capacity, refill_per_sec);
            let after = bucket.refill_elapsed_micros(elapsed_micros);
            prop_assert!(after <= capacity);
            prop_assert!(bucket.available_tokens() <= capacity);
        }

        #[test]
        fn burst_larger_than_capacity_accepts_at_most_capacity(
            capacity in 0u64..500,
            extra in 1u64..500,
            refill_per_sec in 0u64..10_000,
        ) {
            let bucket = TokenBucket::new(capacity, refill_per_sec);
            let now = Instant::now();
            let total_requests = capacity + extra;
            let mut accepted = 0u64;
            let mut rejected = 0u64;

            for _ in 0..total_requests {
                if bucket.try_acquire_at(now) {
                    accepted += 1;
                } else {
                    rejected += 1;
                }
            }

            prop_assert_eq!(accepted, capacity);
            prop_assert_eq!(rejected, extra);
        }

        #[test]
        fn zero_panic_on_arbitrary_inputs(
            capacity in any::<u64>(),
            refill_per_sec in any::<u64>(),
            elapsed_micros in any::<u128>(),
            attempts in 0usize..32,
        ) {
            let bucket = TokenBucket::new(capacity, refill_per_sec);
            let _ = bucket.refill_elapsed_micros(elapsed_micros);
            let now = Instant::now();
            for _ in 0..attempts {
                let _ = bucket.try_acquire_at(now);
            }
            prop_assert!(bucket.available_tokens() <= bucket.capacity());
        }
    }

    #[test]
    fn multi_source_isolation_and_retry_after() {
        let limiter = KeyedRateLimiter::new(2, 10, DEFAULT_MAX_KEYS);
        let now = Instant::now();

        assert!(limiter.try_acquire_at("alpha", now).is_ok());
        assert!(limiter.try_acquire_at("alpha", now).is_ok());

        let err = limiter
            .try_acquire_at("alpha", now)
            .expect_err("alpha should be rate-limited after exhausting capacity");
        assert!(err >= 1, "Retry-After should be at least 1 second");

        // Independent source "beta" must remain unaffected.
        assert!(limiter.try_acquire_at("beta", now).is_ok());
        assert!(limiter.try_acquire_at("beta", now).is_ok());
    }

    #[test]
    fn keyed_limiter_evicts_oldest_beyond_max_keys() {
        let limiter = KeyedRateLimiter::new(5, 10, 3);
        let base = Instant::now();

        assert!(limiter.try_acquire_at("src-1", base).is_ok());
        assert!(limiter
            .try_acquire_at("src-2", base + Duration::from_millis(10))
            .is_ok());
        assert!(limiter
            .try_acquire_at("src-3", base + Duration::from_millis(20))
            .is_ok());
        assert_eq!(limiter.tracked_keys(), 3);

        // Inserting a 4th key should evict the oldest ("src-1") and keep map bounded.
        assert!(limiter
            .try_acquire_at("src-4", base + Duration::from_millis(30))
            .is_ok());
        assert_eq!(limiter.tracked_keys(), 3);
    }
}
